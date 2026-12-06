//! Repackage an Ogg FLAC stream (`application/ogg`, e.g. Radio Paradise's FLAC stream) as a
//! plain FLAC stream (`fLaC` …), for speakers that only play the latter (a KEF LSX refuses Ogg
//! FLAC whatever MIME type it is told; checked 2026-12-05). The audio frames are passed on
//! unchanged, so the stream stays lossless; only the Ogg pages around them are removed.
//!
//! Ogg FLAC ([mapping](https://xiph.org/flac/ogg_mapping.html)): the first packet of a logical
//! stream is `0x7F "FLAC"`, version, header count, then `fLaC` and the STREAMINFO block; the
//! next packets are the other metadata blocks, then one FLAC frame per packet. A live stream
//! can be chained: each song starts a new logical stream with its own headers. Only the first
//! stream's headers are written; later ones are skipped, as a FLAC decoder expects one header.

/// Ogg page capture pattern.
const CAPTURE: &[u8; 4] = b"OggS";
/// Fixed part of an Ogg page header; the segment table follows.
const PAGE_HEADER: usize = 27;
/// Start of the first packet of an Ogg FLAC stream.
const OGG_FLAC_MAGIC: &[u8; 5] = b"\x7fFLAC";
/// Bytes of that first packet before `fLaC`: magic, version (2), header count (2).
const FIRST_PACKET_PREFIX: usize = 9;
/// Header type flag: this page starts a logical stream.
const BOS: u8 = 0x02;
/// Bytes kept while looking for a page start in garbage, so a split pattern is found.
const RESYNC_KEEP: usize = CAPTURE.len() - 1;
/// Largest packet assembled, and largest total of held metadata. A FLAC frame is far smaller;
/// a stream that keeps a packet open (255-byte lacing on every page) or sends metadata without
/// frames would otherwise grow the relay's memory without end.
const MAX_HELD_BYTES: usize = if cfg!(test) { 4096 } else { 4 << 20 };

/// Whether `head` (the first bytes of a stream) is Ogg FLAC: an Ogg page whose first packet is
/// the Ogg FLAC header.
pub fn is_ogg_flac(head: &[u8]) -> bool {
    let Some(segments) = head.get(26).map(|n| *n as usize) else {
        return false;
    };
    head.starts_with(CAPTURE)
        && head
            .get(PAGE_HEADER + segments..)
            .is_some_and(|data| data.starts_with(OGG_FLAC_MAGIC))
}

/// Streaming converter: feed it the Ogg bytes as they arrive, write what it returns.
#[derive(Default)]
pub struct OggFlacToFlac {
    /// Unparsed input (an incomplete page).
    input: Vec<u8>,
    /// The packet being assembled from page segments.
    packet: Vec<u8>,
    /// Metadata blocks of the first logical stream, held until its first audio frame so the
    /// "last metadata block" flag can be set on the right one.
    metadata: Vec<Vec<u8>>,
    /// The header (`fLaC` + metadata) has been written.
    header_written: bool,
    /// Skipping the header packets of a later (chained) logical stream.
    skipping_headers: bool,
    /// A logical stream has started.
    started: bool,
    /// The packet being assembled went past [`MAX_HELD_BYTES`]: dropped up to its end.
    oversized: bool,
    /// Bytes in `metadata`.
    metadata_bytes: usize,
}

impl OggFlacToFlac {
    pub fn new() -> Self {
        Self::default()
    }

    /// Convert the next piece of input; returns the plain FLAC bytes now complete.
    pub fn push(&mut self, data: &[u8]) -> Vec<u8> {
        self.input.extend_from_slice(data);
        let mut out = Vec::new();
        let mut at = 0;
        loop {
            let rest = &self.input[at..];
            if !rest.starts_with(CAPTURE) {
                // Not at a page start: skip to the next one (a stream joined mid-page).
                match find(rest, CAPTURE) {
                    Some(skip) => {
                        at += skip;
                        continue;
                    }
                    None => {
                        at += rest.len().saturating_sub(RESYNC_KEEP);
                        break;
                    }
                }
            }
            let Some(&segments) = rest.get(26) else { break };
            let table_end = PAGE_HEADER + segments as usize;
            let Some(table) = rest.get(PAGE_HEADER..table_end) else {
                break;
            };
            let body_len: usize = table.iter().map(|&s| s as usize).sum();
            if rest.len() < table_end + body_len {
                break;
            }
            let header_type = rest[5];
            let table = table.to_vec();
            let body = rest[table_end..table_end + body_len].to_vec();
            at += table_end + body_len;
            self.page(header_type, &table, &body, &mut out);
        }
        self.input.drain(..at);
        out
    }

    fn page(&mut self, header_type: u8, table: &[u8], body: &[u8], out: &mut Vec<u8>) {
        if header_type & BOS != 0 {
            self.packet.clear();
            if self.started {
                // A chained stream (next song): its headers repeat; keep only its frames.
                self.skipping_headers = true;
            }
            self.started = true;
        }
        let mut offset = 0;
        for &lacing in table {
            let len = lacing as usize;
            if self.packet.len() + len > MAX_HELD_BYTES {
                self.packet.clear();
                self.oversized = true;
            }
            if !self.oversized {
                self.packet.extend_from_slice(&body[offset..offset + len]);
            }
            offset += len;
            if lacing < 255 {
                let packet = std::mem::take(&mut self.packet);
                if !std::mem::take(&mut self.oversized) {
                    self.packet_done(packet, out);
                }
            }
        }
    }

    /// Keep a metadata block until the first frame, while they stay under [`MAX_HELD_BYTES`].
    fn hold_metadata(&mut self, block: Vec<u8>) {
        if self.metadata_bytes + block.len() <= MAX_HELD_BYTES {
            self.metadata_bytes += block.len();
            self.metadata.push(block);
        }
    }

    fn packet_done(&mut self, packet: Vec<u8>, out: &mut Vec<u8>) {
        if packet.is_empty() {
            return;
        }
        if is_frame(&packet) {
            self.skipping_headers = false;
            self.write_header(out);
            out.extend_from_slice(&packet);
        } else if self.skipping_headers || self.header_written {
            // Headers of a chained stream, or metadata after the audio started: not written.
        } else if let Some(first) = packet.strip_prefix(OGG_FLAC_MAGIC.as_slice()) {
            // `fLaC` + STREAMINFO follow the version and header count.
            if let Some(streaminfo) = first
                .get(FIRST_PACKET_PREFIX - OGG_FLAC_MAGIC.len()..)
                .and_then(|p| p.strip_prefix(b"fLaC".as_slice()))
            {
                self.hold_metadata(streaminfo.to_vec());
            }
        } else {
            self.hold_metadata(packet);
        }
    }

    /// `fLaC` and the held metadata blocks, with only the last one flagged as last.
    fn write_header(&mut self, out: &mut Vec<u8>) {
        if self.header_written {
            return;
        }
        self.header_written = true;
        out.extend_from_slice(b"fLaC");
        let count = self.metadata.len();
        for (i, mut block) in std::mem::take(&mut self.metadata).into_iter().enumerate() {
            if let Some(flags) = block.first_mut() {
                if i + 1 == count {
                    *flags |= 0x80;
                } else {
                    *flags &= 0x7f;
                }
            }
            out.extend_from_slice(&block);
        }
    }
}

/// A FLAC audio frame starts with the 14-bit sync code `0b11111111_111110`; a metadata block
/// starts with its type (0–6, 127), which never reads as that.
fn is_frame(packet: &[u8]) -> bool {
    packet.len() >= 2 && packet[0] == 0xff && packet[1] & 0xfe == 0xf8
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A short Ogg FLAC stream and the plain FLAC it becomes, for other modules' tests.
#[cfg(test)]
pub(crate) fn sample_stream() -> (Vec<u8>, Vec<u8>) {
    let mut flac = tests::expected_header();
    flac.extend(tests::frame(1));
    flac.extend(tests::frame(2));
    (tests::song(true), flac)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One Ogg page holding `packets` (each may span segments; `continued` packets end on the
    /// next page). CRC and granule are left zero: the converter does not check them.
    fn page(header_type: u8, packets: &[&[u8]], open_end: bool) -> Vec<u8> {
        let mut table = Vec::new();
        let mut body = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            let mut left = packet.len();
            while left >= 255 {
                table.push(255);
                left -= 255;
            }
            let last = i + 1 == packets.len();
            if !(last && open_end) {
                table.push(left as u8);
            } else if left > 0 {
                panic!("an open packet must be a multiple of 255 bytes on its page");
            }
            body.extend_from_slice(packet);
        }
        let mut page = Vec::new();
        page.extend_from_slice(CAPTURE);
        page.push(0); // version
        page.push(header_type);
        page.extend_from_slice(&[0; 8]); // granule
        page.extend_from_slice(&[1, 0, 0, 0]); // serial
        page.extend_from_slice(&[0; 4]); // sequence
        page.extend_from_slice(&[0; 4]); // crc
        page.push(table.len() as u8);
        page.extend_from_slice(&table);
        page.extend_from_slice(&body);
        page
    }

    /// STREAMINFO block (type 0, length 34), with or without the last flag.
    fn streaminfo(last: bool) -> Vec<u8> {
        let mut block = vec![if last { 0x80 } else { 0x00 }, 0, 0, 34];
        block.extend((0..34).map(|i| i as u8));
        block
    }

    fn first_packet(headers: u16) -> Vec<u8> {
        let mut packet = OGG_FLAC_MAGIC.to_vec();
        packet.extend_from_slice(&[1, 0]);
        packet.extend_from_slice(&headers.to_be_bytes());
        packet.extend_from_slice(b"fLaC");
        packet.extend_from_slice(&streaminfo(false));
        packet
    }

    /// A Vorbis comment block (type 4) as Ogg FLAC carries it.
    fn comment(last: bool) -> Vec<u8> {
        vec![if last { 0x84 } else { 0x04 }, 0, 0, 2, b'h', b'i']
    }

    pub(super) fn frame(n: u8) -> Vec<u8> {
        vec![0xff, 0xf8, 0x69, n, n, n]
    }

    pub(super) fn song(bos_first: bool) -> Vec<u8> {
        let mut bytes = page(if bos_first { BOS } else { 0 }, &[&first_packet(1)], false);
        bytes.extend(page(0, &[&comment(false)], false));
        bytes.extend(page(0, &[&frame(1), &frame(2)], false));
        bytes
    }

    pub(super) fn expected_header() -> Vec<u8> {
        let mut out = b"fLaC".to_vec();
        out.extend(streaminfo(false));
        out.extend(comment(true));
        out
    }

    #[test]
    fn a_stream_becomes_plain_flac_with_the_last_flag_set() {
        let out = OggFlacToFlac::new().push(&song(true));
        let mut expected = expected_header();
        expected.extend(frame(1));
        expected.extend(frame(2));
        assert_eq!(out, expected);
    }

    #[test]
    fn input_split_anywhere_gives_the_same_output() {
        let input = song(true);
        let whole = OggFlacToFlac::new().push(&input);
        for size in [1, 2, 7, 27, 28, 64] {
            let mut converter = OggFlacToFlac::new();
            let out: Vec<u8> = input
                .chunks(size)
                .flat_map(|chunk| converter.push(chunk))
                .collect();
            assert_eq!(out, whole, "chunks of {size}");
        }
    }

    #[test]
    fn a_frame_spanning_pages_is_joined() {
        let big: Vec<u8> = [0xff, 0xf8]
            .into_iter()
            .chain((0..508).map(|i| i as u8))
            .collect();
        let (head, tail) = big.split_at(255);
        let mut input = page(BOS, &[&first_packet(0)], false);
        input.extend(page(0, &[head], true));
        input.extend(page(1, &[tail], false)); // continued packet
        let out = OggFlacToFlac::new().push(&input);
        let mut expected = b"fLaC".to_vec();
        expected.extend(streaminfo(true));
        expected.extend(&big);
        assert_eq!(out, expected);
    }

    #[test]
    fn a_chained_song_keeps_only_its_frames() {
        let mut input = song(true);
        input.extend(song(true)); // the next song: a new logical stream with its own headers
        let out = OggFlacToFlac::new().push(&input);
        let mut expected = expected_header();
        for n in [1, 2, 1, 2] {
            expected.extend(frame(n));
        }
        assert_eq!(out, expected);
    }

    #[test]
    fn a_stream_joined_mid_page_finds_the_next_page() {
        let mut input = b"garbage-before-the-first-page-Ogg".to_vec();
        input.extend(song(true));
        assert_eq!(
            OggFlacToFlac::new().push(&input),
            OggFlacToFlac::new().push(&song(true))
        );
    }

    #[test]
    fn an_endless_packet_or_metadata_is_not_held() {
        let mut converter = OggFlacToFlac::new();
        converter.push(&page(BOS, &[&first_packet(0)], false));
        // Pages of full segments: a packet that never ends.
        let chunk = vec![0u8; 255 * 4];
        for _ in 0..50 {
            converter.push(&page(0, &[&chunk], true));
            assert!(converter.packet.len() <= MAX_HELD_BYTES);
        }
        // Its end drops it; the next frame plays.
        let out = converter.push(&page(1, &[b"", &frame(1)], false));
        assert!(out.ends_with(&frame(1)), "{out:?}");

        let mut converter = OggFlacToFlac::new();
        converter.push(&page(BOS, &[&first_packet(0)], false));
        let block = vec![4u8; 1000];
        for _ in 0..50 {
            converter.push(&page(0, &[&block], false));
        }
        assert!(converter.metadata_bytes <= MAX_HELD_BYTES);
    }

    #[test]
    fn ogg_flac_is_recognised_from_its_first_bytes() {
        assert!(is_ogg_flac(&song(true)));
        assert!(!is_ogg_flac(b"fLaC\x00\x00\x00\x22"));
        assert!(!is_ogg_flac(b"ID3\x04"));
        // Ogg Vorbis: an Ogg page, but not FLAC.
        assert!(!is_ogg_flac(&page(BOS, &[b"\x01vorbis"], false)));
        assert!(!is_ogg_flac(b"OggS"));
    }

    /// Convert a saved stream: `OGG_FLAC_IN=<file> OGG_FLAC_OUT=<file> cargo test
    /// convert_a_saved_stream -- --ignored`
    #[test]
    #[ignore = "needs a saved Ogg FLAC file"]
    fn convert_a_saved_stream() {
        let input = std::fs::read(std::env::var("OGG_FLAC_IN").unwrap()).unwrap();
        assert!(is_ogg_flac(&input));
        let mut converter = OggFlacToFlac::new();
        let out: Vec<u8> = input
            .chunks(16 * 1024)
            .flat_map(|chunk| converter.push(chunk))
            .collect();
        std::fs::write(std::env::var("OGG_FLAC_OUT").unwrap(), out).unwrap();
    }
}
