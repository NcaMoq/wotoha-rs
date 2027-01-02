mod audio_decode;
mod automix_cache;
mod automix_preview;
mod avatar_emoji;
mod beat_this_analysis;
mod cancellable_http;
mod discord;
mod embedded_rten;
mod hls_security;
mod mpeg_ts;
mod neural_resampler;
mod niconico_hls;
mod play_request;
mod player_panel;
mod ranged_http;
mod reconnect;
mod seekable_http;
mod songbird;
mod source_observer;
mod stream_error;
mod tempo_stretch;
mod transition_dsp;
mod update_notes;
mod validated_hls;

pub use audio_decode::{
    AnalysisBackend, AnalysisOutcome, analyze_bytes_for_research, analyze_file_for_research,
};
pub use automix_cache::{
    ANALYSIS_CACHE_SCHEMA_VERSION, ANALYSIS_CACHE_V2_MAX_FILE_BYTES,
    ANALYSIS_CACHE_V2_SCHEMA_VERSION, ANALYSIS_CACHE_V2_UNKNOWN_SCORE, AnalysisCache,
    AnalysisCacheError, AnalysisCacheKey,
};
pub use automix_preview::{
    AutoMixPreview, AutoMixPreviewError, AutoMixPreviewRenderIssue, AutoMixPreviewRenderMetrics,
};
pub use beat_this_analysis::{
    BEAT_MODEL_ASSETS, BEAT_THIS_VCS, BeatModelAssetMetadata, MAX_NEURAL_DURATION,
    MAX_NEURAL_LOW_BAND_SAMPLES, MAX_NEURAL_SAMPLES, NEURAL_SAMPLE_RATE,
    NeuralRhythmDiagnosticResult, adapt_legacy_track_analysis, analyze_neural_rhythm,
    analyze_neural_rhythm_with_diagnostics, analyze_neural_rhythm_with_fallback, model_assets,
    self_check_embedded_models, track_analysis_v2_from_legacy,
    track_analysis_v2_from_legacy_rhythm, track_analysis_v2_from_legacy_with_backend,
    track_analysis_v2_from_legacy_with_neural_rhythm,
};
pub use discord::{DiscordGateway, recommended_cache_settings};
pub use reconnect::reconnect_sidecar_path;
pub use reconnect::{reconnect_self_check_read, reconnect_self_check_write};
pub use songbird::{SongbirdRuntime, SongbirdRuntimeError};
pub use wotoha_core::analysis::TrackAnalysisV2;
