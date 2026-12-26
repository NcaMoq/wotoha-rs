use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io::Cursor,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use base64::Engine as _;
use serenity::all::{Context, EmojiId};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tracing::warn;

const MAX_AVATAR_DOWNLOAD_BYTES: usize = 1024 * 1024;
const MAX_AVATAR_DIMENSION: u32 = 512;
const MAX_AVATAR_PIXELS: u64 = 262_144;
const MAX_AVATAR_PNG_BYTES: usize = 256 * 1024;
const MAX_CONCURRENT_UPLOADS: usize = 2;
const AVATAR_EMOJI_CAP: usize = 500;
const AVATAR_EMOJI_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const AVATAR_FAILURE_BACKOFF: Duration = Duration::from_secs(5 * 60);
const AVATAR_LOAD_BACKOFF: Duration = Duration::from_secs(30);
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AvatarEmoji {
    pub name: String,
    pub id: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ParsedAvatarEmojiName {
    pub user_id: u64,
    pub avatar_key: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AvatarRequestSource {
    Hash(String),
    Default,
}

pub(crate) fn build_avatar_emoji_name(user_id: u64, avatar_hash: Option<&str>) -> Option<String> {
    let suffix = match avatar_hash {
        Some(hash) => {
            let hash = hash.strip_prefix("a_").unwrap_or(hash);
            let key = hash.get(..8)?;
            if !key.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
                return None;
            }
            key.to_ascii_lowercase()
        }
        None => "default".to_owned(),
    };
    let name = format!("u_{user_id}_{suffix}");
    (name.len() <= 32).then_some(name)
}

pub(crate) fn parse_avatar_emoji_name(name: &str) -> Option<ParsedAvatarEmojiName> {
    if name.len() > 32 || !name.is_ascii() {
        return None;
    }
    let rest = name.strip_prefix("u_")?;
    let (user_id, suffix) = rest.split_once('_')?;
    if user_id.is_empty()
        || (user_id.len() > 1 && user_id.starts_with('0'))
        || !user_id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let user_id = user_id.parse().ok()?;
    if suffix == "default" {
        return Some(ParsedAvatarEmojiName {
            user_id,
            avatar_key: None,
        });
    }
    if suffix.len() != 8 || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ParsedAvatarEmojiName {
        user_id,
        avatar_key: Some(suffix.to_ascii_lowercase()),
    })
}

pub(crate) fn avatar_url(user_id: u64, avatar_hash: Option<&str>) -> String {
    match avatar_hash {
        Some(hash) => format!("https://cdn.discordapp.com/avatars/{user_id}/{hash}.png?size=128"),
        None => format!(
            "https://cdn.discordapp.com/embed/avatars/{}.png",
            (user_id >> 22) % 6
        ),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AvatarApiError {
    RateLimited,
    NotFound,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AvatarDeleteOutcome {
    Deleted,
    Missing,
    InUse,
    Failed,
}

#[async_trait]
pub(crate) trait AvatarEmojiApi: Send + Sync {
    async fn list_emojis(&self) -> Result<Vec<AvatarEmoji>, AvatarApiError>;
    async fn fetch_avatar(&self, url: &str) -> Result<Vec<u8>, AvatarApiError>;
    async fn create_emoji(
        &self,
        name: &str,
        image_data_uri: &str,
    ) -> Result<AvatarEmoji, AvatarApiError>;
    async fn delete_emoji(&self, id: u64) -> Result<(), AvatarApiError>;
}

#[derive(Default)]
struct RegistryState {
    loaded: bool,
    load_retry_at: Option<Instant>,
    emojis: HashMap<u64, AvatarEmoji>,
    in_flight: HashSet<String>,
    failed_until: HashMap<String, Instant>,
    last_cleanup: Option<Instant>,
}

#[derive(Clone)]
pub(crate) struct AvatarEmojiManager {
    state: Arc<Mutex<RegistryState>>,
    load_lock: Arc<AsyncMutex<()>>,
    upload_slots: Arc<Semaphore>,
}

impl Default for AvatarEmojiManager {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            load_lock: Arc::default(),
            upload_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_UPLOADS)),
        }
    }
}

impl AvatarEmojiManager {
    pub async fn load_after_ready(&self, api: &dyn AvatarEmojiApi) -> bool {
        self.ensure_loaded(api).await
    }

    async fn ensure_loaded(&self, api: &dyn AvatarEmojiApi) -> bool {
        {
            let state = self.state.lock().expect("avatar emoji state lock");
            if state.loaded {
                return true;
            }
            if state
                .load_retry_at
                .is_some_and(|retry_at| retry_at > Instant::now())
            {
                return false;
            }
        }
        let _load = self.load_lock.lock().await;
        {
            let state = self.state.lock().expect("avatar emoji state lock");
            if state.loaded {
                return true;
            }
            if state
                .load_retry_at
                .is_some_and(|retry_at| retry_at > Instant::now())
            {
                return false;
            }
        }
        match api.list_emojis().await {
            Ok(emojis) => {
                let mut state = self.state.lock().expect("avatar emoji state lock");
                state.emojis = emojis
                    .into_iter()
                    .filter(|emoji| parse_avatar_emoji_name(&emoji.name).is_some())
                    .map(|emoji| (emoji.id, emoji))
                    .collect();
                state.loaded = true;
                state.load_retry_at = None;
                state.last_cleanup = None;
                true
            }
            Err(_) => {
                let mut state = self.state.lock().expect("avatar emoji state lock");
                state.load_retry_at = Some(Instant::now() + AVATAR_LOAD_BACKOFF);
                drop(state);
                warn!("failed to load player avatar emojis");
                false
            }
        }
    }

    pub fn lookup(&self, user_id: u64) -> Option<AvatarEmoji> {
        let state = self.state.lock().expect("avatar emoji state lock");
        if !state.loaded {
            return None;
        }
        state
            .emojis
            .values()
            .filter(|emoji| {
                parse_avatar_emoji_name(&emoji.name).is_some_and(|parsed| parsed.user_id == user_id)
            })
            .max_by_key(|emoji| emoji.id)
            .cloned()
    }

    pub fn registered_emojis(&self) -> Vec<AvatarEmoji> {
        self.state
            .lock()
            .expect("avatar emoji state lock")
            .emojis
            .values()
            .cloned()
            .collect()
    }

    pub async fn ensure_for_request(
        &self,
        api: &dyn AvatarEmojiApi,
        user_id: u64,
        source: AvatarRequestSource,
    ) -> Option<AvatarEmoji> {
        if !self.ensure_loaded(api).await {
            return None;
        }
        let avatar_hash = match &source {
            AvatarRequestSource::Hash(hash) => Some(hash.as_str()),
            AvatarRequestSource::Default => None,
        };
        let name = build_avatar_emoji_name(user_id, avatar_hash)?;
        if let Some(existing) = self.find_name(&name) {
            return Some(existing);
        }
        {
            let mut state = self.state.lock().expect("avatar emoji state lock");
            let now = Instant::now();
            state.failed_until.retain(|_, retry_at| *retry_at > now);
            if state.failed_until.contains_key(&name) || !state.in_flight.insert(name.clone()) {
                return None;
            }
        }

        let _slot = match self.upload_slots.clone().acquire_owned().await {
            Ok(slot) => slot,
            Err(_) => {
                self.finish_request(&name, true);
                return None;
            }
        };
        let image_result = async {
            let image_url = avatar_url(user_id, avatar_hash);
            let input = api.fetch_avatar(&image_url).await?;
            if input.len() > MAX_AVATAR_DOWNLOAD_BYTES {
                return Err(AvatarApiError::Other);
            }
            let image = tokio::task::spawn_blocking(move || process_avatar_png(&input))
                .await
                .map_err(|_| AvatarApiError::Other)?
                .map_err(|_| AvatarApiError::Other)?;
            if image.len() >= MAX_AVATAR_PNG_BYTES {
                return Err(AvatarApiError::Other);
            }
            let image_data_uri = format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(image)
            );
            api.create_emoji(&name, &image_data_uri).await
        }
        .await;

        match image_result {
            Ok(emoji) => {
                let mut state = self.state.lock().expect("avatar emoji state lock");
                state.emojis.insert(emoji.id, emoji.clone());
                state.in_flight.remove(&name);
                state.failed_until.remove(&name);
                Some(emoji)
            }
            Err(_) => {
                self.finish_request(&name, true);
                warn!("failed to create player avatar emoji");
                None
            }
        }
    }

    fn finish_request(&self, name: &str, failed: bool) {
        let mut state = self.state.lock().expect("avatar emoji state lock");
        state.in_flight.remove(name);
        if failed {
            state
                .failed_until
                .insert(name.to_owned(), Instant::now() + AVATAR_FAILURE_BACKOFF);
        }
    }

    fn find_name(&self, name: &str) -> Option<AvatarEmoji> {
        let state = self.state.lock().expect("avatar emoji state lock");
        state
            .emojis
            .values()
            .find(|emoji| emoji.name == name)
            .cloned()
    }

    pub fn cleanup_due(&self) -> bool {
        let state = self.state.lock().expect("avatar emoji state lock");
        state.loaded
            && state
                .last_cleanup
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(24 * 60 * 60))
    }

    pub fn cleanup_delay(&self) -> Option<Duration> {
        let state = self.state.lock().expect("avatar emoji state lock");
        if !state.loaded {
            return None;
        }
        Some(
            state
                .last_cleanup
                .map(|last| Duration::from_secs(24 * 60 * 60).saturating_sub(last.elapsed()))
                .unwrap_or_default(),
        )
    }

    pub fn cleanup_candidates(&self, in_use_ids: &HashSet<u64>, now_ms: u64) -> Vec<u64> {
        let mut state = self.state.lock().expect("avatar emoji state lock");
        if !state.loaded
            || state
                .last_cleanup
                .is_some_and(|last| last.elapsed() < Duration::from_secs(24 * 60 * 60))
        {
            return Vec::new();
        }
        state.last_cleanup = Some(Instant::now());
        select_avatar_emoji_cleanup(
            &state.emojis.values().cloned().collect::<Vec<_>>(),
            in_use_ids,
            now_ms,
        )
    }

    pub fn hide_for_delete(&self, id: u64) -> Option<AvatarEmoji> {
        self.state
            .lock()
            .expect("avatar emoji state lock")
            .emojis
            .remove(&id)
    }

    pub async fn delete_if_unused<F>(
        &self,
        api: &dyn AvatarEmojiApi,
        id: u64,
        is_used: F,
    ) -> AvatarDeleteOutcome
    where
        F: Future<Output = bool>,
    {
        let Some(emoji) = self.hide_for_delete(id) else {
            return AvatarDeleteOutcome::Missing;
        };
        if is_used.await {
            self.restore_lookup(emoji);
            return AvatarDeleteOutcome::InUse;
        }
        match api.delete_emoji(id).await {
            Ok(()) => AvatarDeleteOutcome::Deleted,
            Err(AvatarApiError::NotFound) => AvatarDeleteOutcome::Missing,
            Err(_) => {
                self.restore_lookup(emoji);
                AvatarDeleteOutcome::Failed
            }
        }
    }

    pub fn emojis_for_user_except(&self, user_id: u64, keep_id: u64) -> Vec<AvatarEmoji> {
        self.state
            .lock()
            .expect("avatar emoji state lock")
            .emojis
            .values()
            .filter(|emoji| {
                emoji.id != keep_id
                    && parse_avatar_emoji_name(&emoji.name)
                        .is_some_and(|parsed| parsed.user_id == user_id)
            })
            .cloned()
            .collect()
    }

    pub fn restore_lookup(&self, emoji: AvatarEmoji) {
        let mut state = self.state.lock().expect("avatar emoji state lock");
        if state.loaded && parse_avatar_emoji_name(&emoji.name).is_some() {
            state.emojis.insert(emoji.id, emoji);
        }
    }

    pub(crate) fn is_loaded(&self) -> bool {
        self.state.lock().expect("avatar emoji state lock").loaded
    }
}

pub(crate) fn select_avatar_emoji_cleanup(
    emojis: &[AvatarEmoji],
    in_use_ids: &HashSet<u64>,
    now_ms: u64,
) -> Vec<u64> {
    let owned = emojis
        .iter()
        .filter(|emoji| parse_avatar_emoji_name(&emoji.name).is_some())
        .collect::<Vec<_>>();
    let mut selected = HashSet::new();
    for emoji in &owned {
        let Some(created_at) = emoji_created_at_ms(emoji.id) else {
            continue;
        };
        if !in_use_ids.contains(&emoji.id)
            && now_ms.saturating_sub(created_at) > AVATAR_EMOJI_MAX_AGE.as_millis() as u64
        {
            selected.insert(emoji.id);
        }
    }
    let survivors = owned.len().saturating_sub(selected.len());
    if survivors > AVATAR_EMOJI_CAP {
        let mut oldest = owned
            .iter()
            .filter(|emoji| !in_use_ids.contains(&emoji.id) && !selected.contains(&emoji.id))
            .copied()
            .collect::<Vec<_>>();
        oldest.sort_by_key(|emoji| emoji.id);
        for emoji in oldest.into_iter().take(survivors - AVATAR_EMOJI_CAP) {
            selected.insert(emoji.id);
        }
    }
    let mut selected = selected.into_iter().collect::<Vec<_>>();
    selected.sort_unstable();
    selected
}

fn emoji_created_at_ms(id: u64) -> Option<u64> {
    (id >> 22).checked_add(DISCORD_EPOCH_MS)
}

pub(crate) fn process_avatar_png(input: &[u8]) -> Result<Vec<u8>, String> {
    if input.len() > MAX_AVATAR_DOWNLOAD_BYTES {
        return Err("avatar input exceeds byte limit".to_owned());
    }
    let mut decoder = png::Decoder::new(Cursor::new(input));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    decoder.set_limits(png::Limits {
        bytes: 4 * 1024 * 1024,
    });
    let mut reader = decoder.read_info().map_err(|_| "invalid avatar PNG")?;
    let info = reader.info();
    if info.width == 0
        || info.height == 0
        || info.width > MAX_AVATAR_DIMENSION
        || info.height > MAX_AVATAR_DIMENSION
        || u64::from(info.width) * u64::from(info.height) > MAX_AVATAR_PIXELS
    {
        return Err("avatar dimensions exceed limit".to_owned());
    }
    let width = info.width as usize;
    let height = info.height as usize;
    let output_size = reader
        .output_buffer_size()
        .ok_or_else(|| "avatar buffer size overflow".to_owned())?;
    if output_size > 4 * MAX_AVATAR_PIXELS as usize {
        return Err("avatar decoded size exceeds limit".to_owned());
    }
    let mut decoded = vec![0; output_size];
    let output_info = reader
        .next_frame(&mut decoded)
        .map_err(|_| "avatar PNG decode failed")?;
    let decoded = &decoded[..output_info.buffer_size()];
    let mut rgba = to_rgba8(
        decoded,
        output_info.color_type,
        output_info.bit_depth,
        width,
        height,
    )?;
    apply_round_mask(&mut rgba, width, height)?;

    let mut output = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut output, width as u32, height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::High);
        let mut writer = encoder
            .write_header()
            .map_err(|_| "avatar PNG encode failed")?;
        writer
            .write_image_data(&rgba)
            .map_err(|_| "avatar PNG encode failed")?;
    }
    if output.len() >= MAX_AVATAR_PNG_BYTES {
        return Err("processed avatar exceeds byte limit".to_owned());
    }
    Ok(output)
}

fn to_rgba8(
    input: &[u8],
    color: png::ColorType,
    depth: png::BitDepth,
    width: usize,
    height: usize,
) -> Result<Vec<u8>, String> {
    if depth != png::BitDepth::Eight {
        return Err("unexpected transformed PNG bit depth".to_owned());
    }
    let channels = match color {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return Err("unexpected indexed PNG output".to_owned()),
    };
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| "avatar pixel count overflow".to_owned())?;
    if input.len() != pixel_count.saturating_mul(channels) {
        return Err("invalid decoded avatar byte count".to_owned());
    }
    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for pixel in input.chunks_exact(channels) {
        match color {
            png::ColorType::Grayscale => {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255])
            }
            png::ColorType::GrayscaleAlpha => {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]])
            }
            png::ColorType::Rgb => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]),
            png::ColorType::Rgba => rgba.extend_from_slice(pixel),
            png::ColorType::Indexed => unreachable!(),
        }
    }
    Ok(rgba)
}

pub(crate) fn apply_round_mask(rgba: &mut [u8], width: usize, height: usize) -> Result<(), String> {
    if width == 0 || height == 0 || rgba.len() != width.saturating_mul(height).saturating_mul(4) {
        return Err("invalid avatar dimensions".to_owned());
    }
    let radius = width.min(height) as f64 / 2.0;
    let center_x = width as f64 / 2.0;
    let center_y = height as f64 / 2.0;
    for y in 0..height {
        for x in 0..width {
            let dx = x as f64 + 0.5 - center_x;
            let dy = y as f64 + 0.5 - center_y;
            let distance = (dx * dx + dy * dy).sqrt();
            let coverage = (radius + 0.5 - distance).clamp(0.0, 1.0);
            rgba[(y * width + x) * 4 + 3] =
                ((rgba[(y * width + x) * 4 + 3] as f64) * coverage).round() as u8;
        }
    }
    Ok(())
}

pub(crate) struct SerenityAvatarEmojiApi {
    context: Context,
    client: reqwest::Client,
}

impl SerenityAvatarEmojiApi {
    pub fn new(context: Context) -> Result<Self, AvatarApiError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| AvatarApiError::Other)?;
        Ok(Self { context, client })
    }
}

#[async_trait]
impl AvatarEmojiApi for SerenityAvatarEmojiApi {
    async fn list_emojis(&self) -> Result<Vec<AvatarEmoji>, AvatarApiError> {
        self.context
            .get_application_emojis()
            .await
            .map(|emojis| {
                emojis
                    .into_iter()
                    .map(|emoji| AvatarEmoji {
                        name: emoji.name,
                        id: emoji.id.get(),
                    })
                    .collect()
            })
            .map_err(map_serenity_error)
    }

    async fn fetch_avatar(&self, url: &str) -> Result<Vec<u8>, AvatarApiError> {
        let parsed = url::Url::parse(url).map_err(|_| AvatarApiError::Other)?;
        if parsed.scheme() != "https" || parsed.host_str() != Some("cdn.discordapp.com") {
            return Err(AvatarApiError::Other);
        }
        let response = self
            .client
            .get(parsed)
            .send()
            .await
            .map_err(|_| AvatarApiError::Other)?;
        if response.status().as_u16() == 429 {
            return Err(AvatarApiError::RateLimited);
        }
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|length| length > MAX_AVATAR_DOWNLOAD_BYTES as u64)
        {
            return Err(AvatarApiError::Other);
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        use futures::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| AvatarApiError::Other)?;
            if bytes.len().saturating_add(chunk.len()) > MAX_AVATAR_DOWNLOAD_BYTES {
                return Err(AvatarApiError::Other);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn create_emoji(
        &self,
        name: &str,
        image_data_uri: &str,
    ) -> Result<AvatarEmoji, AvatarApiError> {
        self.context
            .create_application_emoji(name, image_data_uri)
            .await
            .map(|emoji| AvatarEmoji {
                name: emoji.name,
                id: emoji.id.get(),
            })
            .map_err(map_serenity_error)
    }

    async fn delete_emoji(&self, id: u64) -> Result<(), AvatarApiError> {
        self.context
            .delete_application_emoji(EmojiId::new(id))
            .await
            .map_err(|error| match error {
                serenity::Error::Http(ref http_error)
                    if http_error
                        .status_code()
                        .is_some_and(|status| status.as_u16() == 404) =>
                {
                    AvatarApiError::NotFound
                }
                other => map_serenity_error(other),
            })
    }
}

fn map_serenity_error(error: serenity::Error) -> AvatarApiError {
    match error {
        serenity::Error::Http(ref http_error)
            if http_error
                .status_code()
                .is_some_and(|status| status.as_u16() == 429) =>
        {
            AvatarApiError::RateLimited
        }
        _ => AvatarApiError::Other,
    }
}

pub(crate) fn now_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct FakeApi {
        listed: Mutex<Vec<AvatarEmoji>>,
        list_calls: AtomicUsize,
        fetch_calls: AtomicUsize,
        create_calls: AtomicUsize,
        delete_calls: AtomicUsize,
        fail_list: Mutex<bool>,
        fail_create: Mutex<bool>,
        delete_error: Mutex<Option<AvatarApiError>>,
        png: Vec<u8>,
    }

    #[async_trait]
    impl AvatarEmojiApi for FakeApi {
        async fn list_emojis(&self) -> Result<Vec<AvatarEmoji>, AvatarApiError> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            if *self.fail_list.lock().unwrap() {
                return Err(AvatarApiError::Other);
            }
            Ok(self.listed.lock().unwrap().clone())
        }

        async fn fetch_avatar(&self, url: &str) -> Result<Vec<u8>, AvatarApiError> {
            assert!(url.starts_with("https://cdn.discordapp.com/"));
            self.fetch_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.png.clone())
        }

        async fn create_emoji(&self, name: &str, _: &str) -> Result<AvatarEmoji, AvatarApiError> {
            self.create_calls.fetch_add(1, Ordering::SeqCst);
            if *self.fail_create.lock().unwrap() {
                return Err(AvatarApiError::RateLimited);
            }
            Ok(AvatarEmoji {
                name: name.to_owned(),
                id: 10_000_000_000_000_000,
            })
        }

        async fn delete_emoji(&self, _: u64) -> Result<(), AvatarApiError> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            match *self.delete_error.lock().unwrap() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }

    fn sample_png(color: png::ColorType, depth: png::BitDepth, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 4, 4);
            encoder.set_color(color);
            encoder.set_depth(depth);
            if color == png::ColorType::Indexed {
                encoder.set_palette(vec![255, 0, 0, 0, 255, 0]);
            }
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(data).unwrap();
        }
        out
    }

    #[test]
    fn avatar_names_build_and_parse_strictly() {
        let name =
            build_avatar_emoji_name(123, Some("a_abcdef0123456789abcdef0123456789")).unwrap();
        assert_eq!(name, "u_123_abcdef01");
        assert_eq!(
            parse_avatar_emoji_name(&name),
            Some(ParsedAvatarEmojiName {
                user_id: 123,
                avatar_key: Some("abcdef01".to_owned()),
            })
        );
        assert_eq!(
            build_avatar_emoji_name(123, None).as_deref(),
            Some("u_123_default")
        );
        assert!(parse_avatar_emoji_name("u_0123_abcdef01").is_none());
        assert!(parse_avatar_emoji_name("u_123_abcdef0").is_none());
        assert!(parse_avatar_emoji_name("u_123_abcdef01!").is_none());
        assert!(parse_avatar_emoji_name("provider_123_abcdef01").is_none());
        assert_eq!(
            avatar_url(1 << 22, None),
            "https://cdn.discordapp.com/embed/avatars/1.png"
        );
        assert_eq!(
            avatar_url(123, Some("a_abcdef")),
            "https://cdn.discordapp.com/avatars/123/a_abcdef.png?size=128"
        );
    }

    #[test]
    fn round_mask_softens_the_inscribed_circle_edge() {
        let mut rgba = vec![255; 8 * 8 * 4];
        apply_round_mask(&mut rgba, 8, 8).unwrap();
        assert_eq!(rgba[3], 0);
        assert_eq!(rgba[(4 * 8 + 4) * 4 + 3], 255);
        assert!(rgba[19] < 255);
    }

    #[test]
    fn png_inputs_of_all_color_types_and_sixteen_bit_are_converted() {
        let cases = [
            (
                png::ColorType::Grayscale,
                png::BitDepth::Eight,
                vec![120; 16],
            ),
            (
                png::ColorType::GrayscaleAlpha,
                png::BitDepth::Eight,
                vec![120; 32],
            ),
            (png::ColorType::Rgb, png::BitDepth::Eight, vec![120; 48]),
            (png::ColorType::Rgba, png::BitDepth::Eight, vec![120; 64]),
            (png::ColorType::Indexed, png::BitDepth::Eight, vec![0; 16]),
            (
                png::ColorType::Grayscale,
                png::BitDepth::Sixteen,
                vec![0; 32],
            ),
            (
                png::ColorType::GrayscaleAlpha,
                png::BitDepth::Sixteen,
                vec![0; 64],
            ),
            (png::ColorType::Rgb, png::BitDepth::Sixteen, vec![0; 96]),
            (png::ColorType::Rgba, png::BitDepth::Sixteen, vec![0; 128]),
        ];
        for (color, depth, data) in cases {
            let source = sample_png(color, depth, &data);
            let processed = process_avatar_png(&source).unwrap();
            assert!(processed.len() < MAX_AVATAR_PNG_BYTES);
            let decoder = png::Decoder::new(Cursor::new(processed));
            let reader = decoder.read_info().unwrap();
            assert_eq!(reader.info().color_type, png::ColorType::Rgba);
            assert_eq!(reader.info().bit_depth, png::BitDepth::Eight);
            assert_eq!(reader.info().width, 4);
            assert_eq!(reader.info().height, 4);
        }
    }

    #[test]
    fn avatar_png_size_and_dimension_limits_are_enforced() {
        assert!(process_avatar_png(&vec![0; MAX_AVATAR_DOWNLOAD_BYTES + 1]).is_err());
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, MAX_AVATAR_DIMENSION + 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&vec![255; ((MAX_AVATAR_DIMENSION + 1) * 4) as usize])
                .unwrap();
        }
        assert!(process_avatar_png(&out).is_err());

        let width = 400;
        let height = 400;
        let mut noise = Vec::with_capacity(width * height * 4);
        let mut state = 1_u32;
        for _ in 0..width * height * 4 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            noise.push((state >> 24) as u8);
        }
        let source = {
            let mut encoded = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut encoded, width as u32, height as u32);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().unwrap();
                writer.write_image_data(&noise).unwrap();
            }
            encoded
        };
        assert!(source.len() < MAX_AVATAR_DOWNLOAD_BYTES);
        assert!(process_avatar_png(&source).is_err());
    }

    #[test]
    fn cleanup_selects_only_old_or_over_cap_unused_avatar_emojis() {
        let now = now_unix_millis();
        let old_id =
            ((now - AVATAR_EMOJI_MAX_AGE.as_millis() as u64 - 1 - DISCORD_EPOCH_MS) << 22) + 1;
        let mut emojis = vec![AvatarEmoji {
            name: "u_1_abcdef01".into(),
            id: old_id,
        }];
        emojis.push(AvatarEmoji {
            name: "provider_logo".into(),
            id: old_id + 1,
        });
        for index in 0..=AVATAR_EMOJI_CAP {
            emojis.push(AvatarEmoji {
                name: format!("u_{}_default", index + 2),
                id: ((now - DISCORD_EPOCH_MS) << 22) + index as u64 + 100,
            });
        }
        let in_use = HashSet::from([old_id, emojis[2].id]);
        let selected = select_avatar_emoji_cleanup(&emojis, &in_use, now);
        assert!(!selected.contains(&old_id));
        assert!(!selected.contains(&emojis[1].id));
        assert!(!selected.contains(&emojis[2].id));
        assert!(!selected.is_empty());
    }

    #[tokio::test]
    async fn concurrent_requests_upload_only_once_and_restart_reuses_existing_emoji() {
        let api = FakeApi {
            png: sample_png(png::ColorType::Rgba, png::BitDepth::Eight, &[255; 64]),
            ..FakeApi::default()
        };
        let manager = AvatarEmojiManager::default();
        manager.load_after_ready(&api).await;
        let (first, second) = tokio::join!(
            manager.ensure_for_request(
                &api,
                55,
                AvatarRequestSource::Hash("abcdef0123456789abcdef0123456789".to_owned())
            ),
            manager.ensure_for_request(
                &api,
                55,
                AvatarRequestSource::Hash("abcdef0123456789abcdef0123456789".to_owned())
            ),
        );
        assert_eq!(api.create_calls.load(Ordering::SeqCst), 1);
        let emoji = first.or(second).unwrap();
        let restarted = AvatarEmojiManager::default();
        *api.listed.lock().unwrap() = vec![emoji.clone()];
        restarted.load_after_ready(&api).await;
        assert_eq!(restarted.lookup(55), Some(emoji));
        let reused = restarted
            .ensure_for_request(
                &api,
                55,
                AvatarRequestSource::Hash("abcdef0123456789abcdef0123456789".to_owned()),
            )
            .await;
        assert_eq!(reused, restarted.lookup(55));
        assert_eq!(api.create_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn avatar_change_keeps_old_emoji_available_for_safe_cleanup() {
        let old = AvatarEmoji {
            name: "u_55_11111111".to_owned(),
            id: 9_000_000_000_000_000,
        };
        let api = FakeApi {
            listed: Mutex::new(vec![old.clone()]),
            png: sample_png(png::ColorType::Rgba, png::BitDepth::Eight, &[255; 64]),
            ..FakeApi::default()
        };
        let manager = AvatarEmojiManager::default();
        manager.load_after_ready(&api).await;
        let new = manager
            .ensure_for_request(
                &api,
                55,
                AvatarRequestSource::Hash("22222222333333333333333333333333".to_owned()),
            )
            .await
            .unwrap();
        assert_ne!(old.id, new.id);
        assert_eq!(manager.emojis_for_user_except(55, new.id), vec![old]);
    }

    #[tokio::test]
    async fn used_avatar_is_restored_without_a_delete_and_missing_avatar_stays_removed() {
        let emoji = AvatarEmoji {
            name: "u_55_abcdef01".to_owned(),
            id: 9_000_000_000_000_000,
        };
        let api = FakeApi {
            listed: Mutex::new(vec![emoji.clone()]),
            delete_error: Mutex::new(Some(AvatarApiError::NotFound)),
            ..FakeApi::default()
        };
        let manager = AvatarEmojiManager::default();
        manager.load_after_ready(&api).await;

        let used = manager
            .delete_if_unused(&api, emoji.id, async { true })
            .await;
        assert_eq!(used, AvatarDeleteOutcome::InUse);
        assert_eq!(manager.lookup(55), Some(emoji.clone()));
        assert_eq!(api.delete_calls.load(Ordering::SeqCst), 0);

        let missing = manager
            .delete_if_unused(&api, emoji.id, async { false })
            .await;
        assert_eq!(missing, AvatarDeleteOutcome::Missing);
        assert_eq!(manager.lookup(55), None);
        assert_eq!(api.delete_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_load_and_upload_back_off_without_repeating_requests() {
        let api = FakeApi {
            png: sample_png(png::ColorType::Rgba, png::BitDepth::Eight, &[255; 64]),
            ..FakeApi::default()
        };
        let manager = AvatarEmojiManager::default();
        *api.fail_list.lock().unwrap() = true;
        assert!(!manager.load_after_ready(&api).await);
        assert!(!manager.is_loaded());
        assert!(
            manager
                .ensure_for_request(
                    &api,
                    55,
                    AvatarRequestSource::Hash("abcdef0123456789abcdef0123456789".to_owned())
                )
                .await
                .is_none()
        );
        assert_eq!(api.list_calls.load(Ordering::SeqCst), 1);

        *api.fail_list.lock().unwrap() = false;
        let manager = AvatarEmojiManager::default();
        manager.load_after_ready(&api).await;
        *api.fail_create.lock().unwrap() = true;
        assert!(
            manager
                .ensure_for_request(
                    &api,
                    55,
                    AvatarRequestSource::Hash("abcdef0123456789abcdef0123456789".to_owned())
                )
                .await
                .is_none()
        );
        assert!(
            manager
                .ensure_for_request(
                    &api,
                    55,
                    AvatarRequestSource::Hash("abcdef0123456789abcdef0123456789".to_owned())
                )
                .await
                .is_none()
        );
        assert_eq!(api.create_calls.load(Ordering::SeqCst), 1);
    }
}
