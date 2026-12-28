use std::{collections::HashMap, fmt};

const TS_PACKET_BYTES: usize = 188;
const MAX_PSI_SECTION_BYTES: usize = 1024;
const MAX_PES_HEADER_BYTES: usize = 264;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MpegTsError {
    TruncatedPacket,
    CorruptPacket,
    UnsupportedEncryption,
    InvalidSection,
    MissingPat,
    MissingPmt,
    UnsupportedAudio,
    InvalidPes,
    OutputTooLarge,
}

impl fmt::Display for MpegTsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TruncatedPacket => "truncated MPEG-TS packet",
            Self::CorruptPacket => "corrupt MPEG-TS packet",
            Self::UnsupportedEncryption => "encrypted MPEG-TS packets are unsupported",
            Self::InvalidSection => "invalid MPEG-TS PAT or PMT section",
            Self::MissingPat => "MPEG-TS segment has no complete PAT",
            Self::MissingPmt => "MPEG-TS segment has no complete PMT",
            Self::UnsupportedAudio => "MPEG-TS segment uses an unsupported audio stream type",
            Self::InvalidPes => "invalid MPEG-TS audio PES header",
            Self::OutputTooLarge => "MPEG-TS audio output exceeded segment size",
        })
    }
}

impl MpegTsError {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::TruncatedPacket => "mpeg_ts_truncated_packet",
            Self::CorruptPacket => "mpeg_ts_corrupt_packet",
            Self::UnsupportedEncryption => "mpeg_ts_encrypted",
            Self::InvalidSection => "mpeg_ts_invalid_section",
            Self::MissingPat => "mpeg_ts_missing_pat",
            Self::MissingPmt => "mpeg_ts_missing_pmt",
            Self::UnsupportedAudio => "mpeg_ts_unsupported_audio",
            Self::InvalidPes => "mpeg_ts_invalid_pes",
            Self::OutputTooLarge => "mpeg_ts_output_too_large",
        }
    }
}

/// Returns `None` for non-TS media and only the AAC ADTS payload for TS.
pub(crate) fn demux_mpeg_ts_audio(body: &[u8]) -> Result<Option<Vec<u8>>, MpegTsError> {
    if !looks_like_mpeg_ts(body) {
        return Ok(None);
    }
    let mut pat_sections = SectionAssembler::default();
    let mut pmt_sections = SectionAssembler::default();
    let mut pat_pid = None;
    let mut pmt_pid = None;
    let mut audio_pid = None;
    let mut unsupported_audio = false;
    let mut pes = PesAssembler::default();
    let mut output = Vec::new();
    let mut continuity = HashMap::<u16, ContinuityState>::with_capacity(3);

    for (packet_index, packet_bytes) in body.chunks_exact(TS_PACKET_BYTES).enumerate() {
        let offset = packet_index * TS_PACKET_BYTES;
        let packet: &[u8; TS_PACKET_BYTES] = packet_bytes
            .try_into()
            .map_err(|_| MpegTsError::TruncatedPacket)?;
        let packet = match parse_packet(packet) {
            Ok(packet) => packet,
            Err(MpegTsError::UnsupportedEncryption) => {
                return Err(MpegTsError::UnsupportedEncryption);
            }
            Err(error) if has_neighbor_sync(body, offset) => {
                tracing::debug!(reason = error.reason(), "skipping corrupt MPEG-TS packet");
                continue;
            }
            Err(error) => return Err(error),
        };
        if packet.pid != 0 && Some(packet.pid) != pmt_pid && Some(packet.pid) != audio_pid {
            continue;
        }
        if packet.discontinuity {
            continuity.remove(&packet.pid);
            if Some(packet.pid) == audio_pid {
                pes.reset();
            }
        }
        if packet.has_payload {
            match check_continuity(packet, &mut continuity) {
                ContinuityStatus::Duplicate => continue,
                ContinuityStatus::Gap => {
                    if packet.pid == 0 {
                        pat_sections.reset();
                    } else if Some(packet.pid) == pmt_pid {
                        pmt_sections.reset();
                    } else if Some(packet.pid) == audio_pid {
                        pes.reset();
                    }
                    if !packet.payload_unit_start {
                        continue;
                    }
                }
                ContinuityStatus::Next => {}
            }
        }
        let Some(payload) = packet.payload else {
            continue;
        };

        if packet.pid == 0 {
            for section in pat_sections.push(payload, packet.payload_unit_start)? {
                if let Some(new_pmt_pid) = parse_pat_section(&section)? {
                    if pmt_pid != Some(new_pmt_pid) {
                        pmt_pid = Some(new_pmt_pid);
                        pmt_sections = SectionAssembler::default();
                        audio_pid = None;
                        unsupported_audio = false;
                        pes.reset();
                        continuity.clear();
                    }
                    pat_pid = Some(new_pmt_pid);
                }
            }
        } else if Some(packet.pid) == pmt_pid {
            for section in pmt_sections.push(payload, packet.payload_unit_start)? {
                let (new_audio_pid, has_unsupported_audio) = parse_pmt_section(&section)?;
                unsupported_audio |= has_unsupported_audio;
                if new_audio_pid.is_some() && audio_pid != new_audio_pid {
                    audio_pid = new_audio_pid;
                    pes.reset();
                }
            }
        } else if Some(packet.pid) == audio_pid {
            pes.push(payload, packet.payload_unit_start, &mut output, body.len())?;
        }
    }

    if pat_pid.is_none() {
        return Err(MpegTsError::MissingPat);
    }
    if pmt_pid.is_none() || !pmt_sections.seen_section {
        return Err(MpegTsError::MissingPmt);
    }
    if pes.active && pes.header_length.is_none() {
        return Err(MpegTsError::InvalidPes);
    }
    if audio_pid.is_none() && unsupported_audio {
        return Err(MpegTsError::UnsupportedAudio);
    }
    pes.finish(&mut output, body.len())?;
    Ok(Some(output))
}

fn has_neighbor_sync(body: &[u8], offset: usize) -> bool {
    let next_offset = offset.saturating_add(TS_PACKET_BYTES);
    let has_next_sync = body.get(next_offset) == Some(&0x47);
    let has_previous_sync =
        offset >= TS_PACKET_BYTES && body.get(offset - TS_PACKET_BYTES) == Some(&0x47);
    has_next_sync || has_previous_sync
}

fn looks_like_mpeg_ts(body: &[u8]) -> bool {
    body.first() == Some(&0x47)
        && [TS_PACKET_BYTES, TS_PACKET_BYTES * 2]
            .into_iter()
            .all(|offset| body.get(offset).is_none_or(|byte| *byte == 0x47))
}

#[derive(Clone, Copy)]
struct Packet<'a> {
    bytes: &'a [u8; TS_PACKET_BYTES],
    pid: u16,
    continuity_counter: u8,
    payload_unit_start: bool,
    discontinuity: bool,
    has_payload: bool,
    payload: Option<&'a [u8]>,
}

fn parse_packet(bytes: &[u8; TS_PACKET_BYTES]) -> Result<Packet<'_>, MpegTsError> {
    if bytes[0] != 0x47 || bytes[1] & 0x80 != 0 {
        return Err(MpegTsError::CorruptPacket);
    }
    if bytes[3] & 0xc0 != 0 {
        return Err(MpegTsError::UnsupportedEncryption);
    }
    let adaptation_control = (bytes[3] >> 4) & 0x03;
    if adaptation_control == 0 {
        return Err(MpegTsError::CorruptPacket);
    }
    let has_adaptation = adaptation_control & 0x02 != 0;
    let has_payload = adaptation_control & 0x01 != 0;
    let mut payload_start = 4;
    let mut discontinuity = false;
    if has_adaptation {
        let length = usize::from(bytes[4]);
        let end = 5usize
            .checked_add(length)
            .ok_or(MpegTsError::CorruptPacket)?;
        if end > TS_PACKET_BYTES {
            return Err(MpegTsError::CorruptPacket);
        }
        if length > 0 {
            discontinuity = bytes[5] & 0x80 != 0;
        }
        payload_start = end;
    }
    let payload = (has_payload && payload_start < TS_PACKET_BYTES).then(|| &bytes[payload_start..]);
    Ok(Packet {
        bytes,
        pid: (u16::from(bytes[1] & 0x1f) << 8) | u16::from(bytes[2]),
        continuity_counter: bytes[3] & 0x0f,
        payload_unit_start: bytes[1] & 0x40 != 0,
        discontinuity,
        has_payload,
        payload,
    })
}

#[derive(Clone)]
struct ContinuityState {
    counter: u8,
    packet: [u8; TS_PACKET_BYTES],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContinuityStatus {
    Next,
    Duplicate,
    Gap,
}

fn check_continuity(
    packet: Packet<'_>,
    states: &mut HashMap<u16, ContinuityState>,
) -> ContinuityStatus {
    let status = if let Some(previous) = states.get(&packet.pid) {
        if packet.continuity_counter == previous.counter {
            if packet.bytes == &previous.packet {
                return ContinuityStatus::Duplicate;
            } else {
                ContinuityStatus::Gap
            }
        } else if packet.continuity_counter != (previous.counter + 1) & 0x0f {
            ContinuityStatus::Gap
        } else {
            ContinuityStatus::Next
        }
    } else {
        ContinuityStatus::Next
    };
    states.insert(
        packet.pid,
        ContinuityState {
            counter: packet.continuity_counter,
            packet: *packet.bytes,
        },
    );
    status
}

#[derive(Default)]
struct SectionAssembler {
    buffer: Vec<u8>,
    seen_section: bool,
}

impl SectionAssembler {
    fn reset(&mut self) {
        self.buffer.clear();
    }

    fn push(
        &mut self,
        payload: &[u8],
        payload_unit_start: bool,
    ) -> Result<Vec<Vec<u8>>, MpegTsError> {
        let mut sections = Vec::new();
        if payload_unit_start {
            let Some(pointer) = payload.first().copied().map(usize::from) else {
                return Err(MpegTsError::InvalidSection);
            };
            let after_pointer = payload.get(1..).ok_or(MpegTsError::InvalidSection)?;
            if pointer > after_pointer.len() {
                return Err(MpegTsError::InvalidSection);
            }
            if !self.buffer.is_empty() {
                self.consume(&after_pointer[..pointer], false, &mut sections)?;
                // A new payload-unit start is a recovery boundary. If the old
                // section did not finish within the pointer bytes, discard it.
                self.buffer.clear();
            }
            self.buffer.clear();
            self.consume(&after_pointer[pointer..], true, &mut sections)?;
        } else if !self.buffer.is_empty() {
            self.consume(payload, true, &mut sections)?;
        }
        self.seen_section |= !sections.is_empty();
        Ok(sections)
    }

    fn consume(
        &mut self,
        bytes: &[u8],
        allow_section_start: bool,
        sections: &mut Vec<Vec<u8>>,
    ) -> Result<(), MpegTsError> {
        let mut cursor = 0;
        while cursor < bytes.len() {
            if self.buffer.is_empty() && (!allow_section_start || bytes[cursor] == 0xff) {
                break;
            }
            let target = if self.buffer.len() < 3 {
                self.buffer.len() + (3 - self.buffer.len()).min(bytes.len() - cursor)
            } else {
                let section_length =
                    (usize::from(self.buffer[1] & 0x0f) << 8) | usize::from(self.buffer[2]);
                if !(4..=1021).contains(&section_length) {
                    return Err(MpegTsError::InvalidSection);
                }
                3 + section_length
            };
            let amount = (target - self.buffer.len()).min(bytes.len() - cursor);
            if self.buffer.len().saturating_add(amount) > MAX_PSI_SECTION_BYTES {
                return Err(MpegTsError::InvalidSection);
            }
            self.buffer
                .extend_from_slice(&bytes[cursor..cursor + amount]);
            cursor += amount;
            if self.buffer.len() >= 3 {
                let section_length =
                    (usize::from(self.buffer[1] & 0x0f) << 8) | usize::from(self.buffer[2]);
                if !(4..=1021).contains(&section_length) {
                    return Err(MpegTsError::InvalidSection);
                }
                if self.buffer.len() == 3 + section_length {
                    sections.push(std::mem::take(&mut self.buffer));
                }
            }
        }
        Ok(())
    }
}

fn parse_pat_section(section: &[u8]) -> Result<Option<u16>, MpegTsError> {
    validate_section(section, 0x00)?;
    if section.len() < 12 || !(section.len() - 12).is_multiple_of(4) {
        return Err(MpegTsError::InvalidSection);
    }
    for entry in section[8..section.len() - 4].chunks_exact(4) {
        let program = u16::from_be_bytes([entry[0], entry[1]]);
        if program != 0 {
            return Ok(Some(
                (u16::from(entry[2] & 0x1f) << 8) | u16::from(entry[3]),
            ));
        }
    }
    Ok(None)
}

fn parse_pmt_section(section: &[u8]) -> Result<(Option<u16>, bool), MpegTsError> {
    validate_section(section, 0x02)?;
    if section.len() < 16 {
        return Err(MpegTsError::InvalidSection);
    }
    let program_info_length = (usize::from(section[10] & 0x0f) << 8) | usize::from(section[11]);
    let mut cursor = 12usize
        .checked_add(program_info_length)
        .ok_or(MpegTsError::InvalidSection)?;
    let entries_end = section.len() - 4;
    if cursor > entries_end {
        return Err(MpegTsError::InvalidSection);
    }
    let mut first_aac = None;
    let mut unsupported_audio = false;
    while cursor < entries_end {
        let header_end = cursor.checked_add(5).ok_or(MpegTsError::InvalidSection)?;
        let entry = section
            .get(cursor..header_end)
            .ok_or(MpegTsError::InvalidSection)?;
        let stream_type = entry[0];
        let pid = (u16::from(entry[1] & 0x1f) << 8) | u16::from(entry[2]);
        let descriptors_length = (usize::from(entry[3] & 0x0f) << 8) | usize::from(entry[4]);
        cursor = header_end
            .checked_add(descriptors_length)
            .ok_or(MpegTsError::InvalidSection)?;
        if cursor > entries_end {
            return Err(MpegTsError::InvalidSection);
        }
        if stream_type == 0x0f && first_aac.is_none() {
            first_aac = Some(pid);
        } else if matches!(stream_type, 0x03 | 0x04 | 0x11 | 0x81 | 0x87 | 0x8a) {
            unsupported_audio = true;
        }
    }
    Ok((first_aac, unsupported_audio))
}

fn validate_section(section: &[u8], table_id: u8) -> Result<(), MpegTsError> {
    if section.len() < 3
        || section[0] != table_id
        || (3 + ((usize::from(section[1] & 0x0f) << 8) | usize::from(section[2]))) != section.len()
    {
        return Err(MpegTsError::InvalidSection);
    }
    Ok(())
}

#[derive(Default)]
struct PesAssembler {
    header: Vec<u8>,
    header_length: Option<usize>,
    active: bool,
    pending: Vec<u8>,
}

impl PesAssembler {
    fn reset(&mut self) {
        self.header.clear();
        self.header_length = None;
        self.active = false;
        self.pending.clear();
    }

    fn push(
        &mut self,
        payload: &[u8],
        payload_unit_start: bool,
        output: &mut Vec<u8>,
        output_limit: usize,
    ) -> Result<(), MpegTsError> {
        if payload_unit_start {
            if self.active && self.header_length.is_none() {
                return Err(MpegTsError::InvalidPes);
            }
            append_bounded(output, &self.pending, output_limit)?;
            self.pending.clear();
            self.header.clear();
            self.header_length = None;
            self.active = true;
        } else if !self.active {
            return Ok(());
        }

        let mut cursor = 0;
        while self.header_length.is_none() {
            let desired = if self.header.len() < 9 {
                9
            } else {
                9 + usize::from(self.header[8])
            };
            let amount = (desired - self.header.len()).min(payload.len() - cursor);
            self.header
                .extend_from_slice(&payload[cursor..cursor + amount]);
            cursor += amount;
            if self.header.len() >= 3 && self.header[..3] != [0x00, 0x00, 0x01] {
                return Err(MpegTsError::InvalidPes);
            }
            if self.header.len() >= 4 && !(0xc0..=0xdf).contains(&self.header[3]) {
                return Err(MpegTsError::InvalidPes);
            }
            if self.header.len() >= 9 {
                if self.header[6] & 0xc0 != 0x80 {
                    return Err(MpegTsError::InvalidPes);
                }
                let length = 9 + usize::from(self.header[8]);
                if length > MAX_PES_HEADER_BYTES {
                    return Err(MpegTsError::InvalidPes);
                }
                self.header_length = Some(length);
            }
            if cursor == payload.len() && self.header_length.is_none() {
                return Ok(());
            }
        }

        if self.header.len() < self.header_length.unwrap_or(usize::MAX) {
            let target = self.header_length.unwrap_or(usize::MAX);
            let amount = (target - self.header.len()).min(payload.len() - cursor);
            self.header
                .extend_from_slice(&payload[cursor..cursor + amount]);
            cursor += amount;
            if self.header.len() < target {
                return Ok(());
            }
        }
        if output
            .len()
            .saturating_add(self.pending.len())
            .saturating_add(payload.len() - cursor)
            > output_limit
        {
            return Err(MpegTsError::OutputTooLarge);
        }
        self.pending.extend_from_slice(&payload[cursor..]);
        Ok(())
    }

    fn finish(&mut self, output: &mut Vec<u8>, output_limit: usize) -> Result<(), MpegTsError> {
        if self.active && self.header_length.is_some() {
            append_bounded(output, &self.pending, output_limit)?;
        }
        self.reset();
        Ok(())
    }
}

fn append_bounded(
    output: &mut Vec<u8>,
    bytes: &[u8],
    output_limit: usize,
) -> Result<(), MpegTsError> {
    if output.len().saturating_add(bytes.len()) > output_limit {
        return Err(MpegTsError::OutputTooLarge);
    }
    output.extend_from_slice(bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use songbird::input::{
        AsyncReadOnlySource, AudioStream, Input, LiveInput,
        codecs::{get_codec_registry, get_probe},
    };
    use tokio::io::{AsyncWriteExt, duplex};

    use super::{MpegTsError, TS_PACKET_BYTES, demux_mpeg_ts_audio};

    fn packet(pid: u16, start: bool, counter: u8, payload: &[u8], discontinuity: bool) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut packet = vec![0xff; 188];
        packet[0] = 0x47;
        packet[1] = ((pid >> 8) as u8 & 0x1f) | if start { 0x40 } else { 0 };
        packet[2] = pid as u8;
        packet[3] = (counter & 0x0f) | if payload.len() == 184 { 0x10 } else { 0x30 };
        let payload_start = if payload.len() == 184 {
            4
        } else {
            let adaptation_length = 183 - payload.len();
            packet[4] = adaptation_length as u8;
            if adaptation_length > 0 {
                packet[5] = if discontinuity { 0x80 } else { 0 };
            }
            5 + adaptation_length
        };
        packet[payload_start..payload_start + payload.len()].copy_from_slice(payload);
        packet
    }

    fn pat() -> Vec<u8> {
        vec![
            0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xe1, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ]
    }

    fn pmt(stream_type: u8, audio_pid: u16) -> Vec<u8> {
        vec![
            0x02,
            0xb0,
            0x12,
            0x00,
            0x01,
            0xc1,
            0x00,
            0x00,
            0xe1,
            0x01,
            0xf0,
            0x00,
            stream_type,
            0xe0 | ((audio_pid >> 8) as u8 & 0x1f),
            audio_pid as u8,
            0xf0,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
        ]
    }

    fn pes(payload: &[u8]) -> Vec<u8> {
        let mut result = vec![0x00, 0x00, 0x01, 0xc0, 0x00, 0x00, 0x80, 0x00, 0x00];
        result.extend_from_slice(payload);
        result
    }

    fn psi_packet(pid: u16, counter: u8, section: &[u8]) -> Vec<u8> {
        let mut payload = vec![0];
        payload.extend_from_slice(section);
        packet(pid, true, counter, &payload, false)
    }

    fn psi_packets(pid: u16, section: &[u8]) -> Vec<Vec<u8>> {
        let first_length = section.len().min(183);
        let mut first_payload = vec![0];
        first_payload.extend_from_slice(&section[..first_length]);
        let mut packets = vec![packet(pid, true, 0, &first_payload, false)];
        for (counter, chunk) in section[first_length..].chunks(184).enumerate() {
            packets.push(packet(pid, false, (counter as u8 + 1) & 0x0f, chunk, false));
        }
        packets
    }

    fn pmt_with_program_descriptors(descriptor_bytes: usize) -> Vec<u8> {
        assert!(descriptor_bytes <= 0x0fff);
        let mut section = pmt(0x0f, 0x101);
        let section_length = 18 + descriptor_bytes;
        section[1] = 0xb0 | ((section_length >> 8) as u8 & 0x0f);
        section[2] = section_length as u8;
        section[15] = 0xf0 | ((descriptor_bytes >> 8) as u8 & 0x0f);
        section[16] = descriptor_bytes as u8;
        let crc_offset = section.len() - 4;
        section.splice(crc_offset..crc_offset, vec![0; descriptor_bytes]);
        section
    }

    #[test]
    fn psi_sections_parse_from_pointer_field_payloads() {
        let mut pat_assembler = super::SectionAssembler::default();
        let mut pmt_assembler = super::SectionAssembler::default();
        let mut pat_payload = vec![0];
        pat_payload.extend_from_slice(&pat());
        let mut pmt_payload = vec![0];
        pmt_payload.extend_from_slice(&pmt(0x0f, 0x101));
        let pat_sections = pat_assembler.push(&pat_payload, true).unwrap();
        let pmt_sections = pmt_assembler.push(&pmt_payload, true).unwrap();
        assert_eq!(pat_sections[0], pat());
        assert_eq!(pmt_sections[0], pmt(0x0f, 0x101));
        assert_eq!(
            super::parse_pat_section(&pat_sections[0]).unwrap(),
            Some(0x100)
        );
        assert_eq!(
            super::parse_pmt_section(&pmt_sections[0]).unwrap(),
            (Some(0x101), false)
        );
    }

    fn ts_with_audio(audio: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        result.extend(psi_packet(0, 0, &pat()));
        result.extend(psi_packet(0x100, 0, &pmt(0x0f, 0x101)));
        let pes = pes(audio);
        for (counter, chunk) in pes.chunks(184).enumerate() {
            result.extend(packet(0x101, counter == 0, counter as u8, chunk, false));
        }
        result
    }

    #[test]
    fn demuxes_pmts_split_across_two_and_three_transport_packets() {
        for descriptor_bytes in [200, 400] {
            let audio = b"audio after a multi-packet PMT";
            let mut data = Vec::new();
            data.extend(psi_packet(0, 0, &pat()));
            for packet in psi_packets(0x100, &pmt_with_program_descriptors(descriptor_bytes)) {
                data.extend(packet);
            }
            data.extend(packet(0x101, true, 0, &pes(audio), false));

            assert_eq!(
                demux_mpeg_ts_audio(&data).unwrap().unwrap(),
                audio,
                "descriptor bytes: {descriptor_bytes}"
            );
        }
    }

    #[test]
    fn extracts_aac_and_ignores_interleaved_video_and_id3_with_adaptation_stuffing() {
        let audio = b"audio payload that spans several transport packets....................................................";
        let mut data = Vec::new();
        data.extend(psi_packet(0, 0, &pat()));
        data.extend(psi_packet(0x100, 0, &pmt(0x0f, 0x101)));
        let pes = pes(audio);
        for (counter, chunk) in pes.chunks(23).enumerate() {
            data.extend(packet(
                0x101,
                counter == 0,
                counter as u8,
                chunk,
                counter == 0,
            ));
            if counter == 1 {
                data.extend(packet(0x103, true, 0, b"video payload", false));
            }
            if counter == 2 {
                data.extend(packet(0x102, true, 0, b"ID3 timed metadata", false));
            }
        }
        let demuxed = demux_mpeg_ts_audio(&data).unwrap().unwrap();
        assert_eq!(demuxed, audio);
    }

    #[test]
    fn drops_duplicate_audio_packets_with_same_continuity_counter() {
        let audio = b"deduplicated";
        let mut data = Vec::new();
        data.extend(psi_packet(0, 0, &pat()));
        data.extend(psi_packet(0x100, 0, &pmt(0x0f, 0x101)));
        let audio_packet = packet(0x101, true, 0, &pes(audio), false);
        data.extend(&audio_packet);
        data.extend(audio_packet);
        assert_eq!(demux_mpeg_ts_audio(&data).unwrap().unwrap(), audio);
    }

    #[test]
    fn reports_unsupported_audio_and_bad_section_lengths() {
        let mut unsupported = Vec::new();
        unsupported.extend(psi_packet(0, 0, &pat()));
        unsupported.extend(psi_packet(0x100, 0, &pmt(0x03, 0x101)));
        assert_eq!(
            demux_mpeg_ts_audio(&unsupported),
            Err(MpegTsError::UnsupportedAudio)
        );

        let mut malformed_pat = pat();
        malformed_pat[2] = 0x02;
        let mut corrupt = Vec::new();
        corrupt.extend(psi_packet(0, 0, &malformed_pat));
        assert_eq!(
            demux_mpeg_ts_audio(&corrupt),
            Err(MpegTsError::InvalidSection)
        );
    }

    #[test]
    fn valid_segment_without_audio_emits_no_bytes() {
        let mut data = Vec::new();
        data.extend(psi_packet(0, 0, &pat()));
        data.extend(psi_packet(0x100, 0, &pmt(0x02, 0x101)));
        assert_eq!(demux_mpeg_ts_audio(&data).unwrap(), Some(Vec::new()));
    }

    #[test]
    fn ignores_incomplete_final_packets_and_sections() {
        let mut truncated = ts_with_audio(b"short");
        truncated.pop();
        assert_eq!(demux_mpeg_ts_audio(&truncated).unwrap(), Some(Vec::new()));

        let mut partial_section = ts_with_audio(b"complete");
        let mut partial_pmt = vec![0];
        partial_pmt.extend_from_slice(&pmt(0x0f, 0x101)[..5]);
        partial_section.extend(packet(0x100, true, 1, &partial_pmt, false));
        assert_eq!(
            demux_mpeg_ts_audio(&partial_section).unwrap().unwrap(),
            b"complete"
        );

        let mut truncated_pes = Vec::new();
        truncated_pes.extend(psi_packet(0, 0, &pat()));
        truncated_pes.extend(psi_packet(0x100, 0, &pmt(0x0f, 0x101)));
        truncated_pes.extend(packet(0x101, true, 0, &[0x00, 0x00, 0x01, 0xc0], false));
        assert_eq!(
            demux_mpeg_ts_audio(&truncated_pes),
            Err(MpegTsError::InvalidPes)
        );
    }

    #[test]
    fn continuity_gap_drops_unfinished_pes_and_resumes_at_next_start() {
        let mut data = Vec::new();
        data.extend(psi_packet(0, 0, &pat()));
        data.extend(psi_packet(0x100, 0, &pmt(0x0f, 0x101)));
        let unfinished = pes(&[b'x'; 175]);
        data.extend(packet(0x101, true, 0, &unfinished, false));
        data.extend(packet(0x101, true, 2, &pes(b"recovered"), false));

        assert_eq!(demux_mpeg_ts_audio(&data).unwrap().unwrap(), b"recovered");
    }

    #[test]
    fn skips_corrupt_packet_when_transport_sync_continues() {
        let mut data = Vec::new();
        data.extend(psi_packet(0, 0, &pat()));
        data.extend(psi_packet(0x100, 0, &pmt(0x0f, 0x101)));
        let first_pes = pes(&[b'x'; 250]);
        for (counter, chunk) in first_pes.chunks(184).enumerate() {
            data.extend(packet(0x101, counter == 0, counter as u8, chunk, false));
        }
        data.extend(packet(0x101, true, 2, &pes(b"recovered"), false));
        data[3 * TS_PACKET_BYTES] = 0;

        assert_eq!(demux_mpeg_ts_audio(&data).unwrap().unwrap(), b"recovered");
    }

    #[test]
    fn fixed_seed_mutations_and_truncations_never_panic_or_expand_output() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let source = ts_with_audio(&[0x55; 900]);
        let mut state = 0x91e1_0da5_u32;
        for _ in 0..4096 {
            let mut candidate = source.clone();
            let mutation_count = (state as usize % 4) + 1;
            for _ in 0..mutation_count {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let index = state as usize % candidate.len();
                state = state.rotate_left(7).wrapping_add(0x9e37_79b9);
                candidate[index] ^= (state as u8) | 1;
            }
            if state & 1 != 0 {
                state = state.rotate_left(11).wrapping_add(0x7f4a_7c15);
                candidate.truncate(state as usize % (candidate.len() + 1));
            }

            let result = catch_unwind(AssertUnwindSafe(|| demux_mpeg_ts_audio(&candidate)));
            let result = result.expect("mutated MPEG-TS input must not panic");
            if let Ok(Some(output)) = result {
                assert!(output.len() <= candidate.len());
            }
        }
    }

    #[test]
    fn passes_through_non_ts_media() {
        for media in [b"ID3mp3 bytes".as_slice(), b"\x00\x00\x00\x18ftypisom"] {
            assert_eq!(demux_mpeg_ts_audio(media).unwrap(), None);
        }

        let mut starts_with_ff = vec![0xff; TS_PACKET_BYTES * 3];
        starts_with_ff[TS_PACKET_BYTES] = 0x47;
        starts_with_ff[TS_PACKET_BYTES * 2] = 0x47;
        assert_eq!(demux_mpeg_ts_audio(&starts_with_ff).unwrap(), None);

        let mut fmp4_with_sync_bytes = vec![0; TS_PACKET_BYTES * 3];
        fmp4_with_sync_bytes[..8].copy_from_slice(b"\x00\x00\x00\x18ftyp");
        fmp4_with_sync_bytes[TS_PACKET_BYTES] = 0x47;
        fmp4_with_sync_bytes[TS_PACKET_BYTES * 2] = 0x47;
        assert_eq!(demux_mpeg_ts_audio(&fmp4_with_sync_bytes).unwrap(), None);
    }

    #[tokio::test]
    async fn extracted_adts_decodes_through_symphonia() {
        let source = include_bytes!("../fixtures/attachments/tone.aac");
        let frames = adts_frames(source, 3);
        assert!(frames.len() > 20);
        let demuxed = demux_mpeg_ts_audio(&ts_with_audio(frames))
            .unwrap()
            .unwrap();
        let (mut writer, reader) = duplex(64 * 1024);
        tokio::spawn(async move {
            writer.write_all(&demuxed).await.unwrap();
        });
        let input = Input::Live(
            LiveInput::Raw(AudioStream {
                input: Box::new(songbird::input::AsyncAdapterStream::new(
                    Box::new(AsyncReadOnlySource::new(reader)),
                    64 * 1024,
                )),
            }),
            None,
        );
        let playable = input
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .expect("ADTS output should be playable");
        let Input::Live(LiveInput::Parsed(mut parsed), _) = playable else {
            panic!("ADTS should be parsed");
        };
        let mut decoded_frames = 0;
        while let Ok(packet) = parsed.format.next_packet() {
            if packet.track_id() == parsed.track_id
                && let Ok(decoded) = parsed.decoder.decode(&packet)
            {
                decoded_frames += decoded.frames();
            }
        }
        assert!(decoded_frames > 0);
    }

    fn adts_frames(data: &[u8], count: usize) -> &[u8] {
        let mut cursor = 0;
        for _ in 0..count {
            let header = data.get(cursor..cursor + 7).expect("ADTS header");
            assert_eq!(header[0], 0xff);
            assert_eq!(header[1] & 0xf6, 0xf0);
            let frame_length = (usize::from(header[3] & 0x03) << 11)
                | (usize::from(header[4]) << 3)
                | usize::from(header[5] >> 5);
            assert!(frame_length >= 7);
            cursor += frame_length;
        }
        &data[..cursor]
    }
}
