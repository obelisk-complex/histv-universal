//! Whether a transport stream can have a sound track read apart from its
//! picture, which keeps the source's clock as it is.

use std::collections::BTreeMap;
use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::events::BatchControl;

/// Ticks a second of a PES timestamp.
const HERTZ: u64 = 90_000;

/// What one track of the stream is, by its PID.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Track {
    Picture,
    Sound,
    /// AAC that is to be read without a parser: each PES has to hold whole
    /// frames.
    Framed,
}

struct Pid {
    track: Track,
    pes: Vec<u8>,
    open: bool,
    last: Option<u64>,
    counter: Option<u8>,
}

pub(crate) struct Walk(BTreeMap<u16, Pid>);

impl Walk {
    pub(crate) fn new(tracks: &[(u16, Track)]) -> Self {
        let pid = |track| Pid {
            track,
            pes: Vec::new(),
            open: false,
            last: None,
            counter: None,
        };
        Self(tracks.iter().map(|&(id, t)| (id, pid(t))).collect())
    }

    /// Take one packet of 188 bytes. False once the stream is not safe.
    pub(crate) fn packet(&mut self, p: &[u8]) -> bool {
        if p.len() < 188 || p[0] != 0x47 {
            return false;
        }
        let id = u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]);
        let Some(pid) = self.0.get_mut(&id) else {
            return true;
        };
        // Damaged or scrambled.
        if p[1] & 0x80 != 0 || p[3] & 0xC0 != 0 {
            return false;
        }
        if p[3] & 0x10 == 0 {
            return true;
        }
        // A packet may be sent twice.
        if pid.counter.replace(p[3] & 0x0F) == Some(p[3] & 0x0F) {
            return true;
        }
        let at = 4 + if p[3] & 0x20 == 0 {
            0
        } else {
            1 + usize::from(p[4])
        };
        let Some(payload) = p.get(at..188) else {
            return true;
        };
        if p[1] & 0x40 != 0 {
            if pid.open && !close(pid, false) {
                return false;
            }
            pid.pes.clear();
            pid.open = true;
        }
        // Only a framed track is looked at past its header.
        if pid.open && (pid.track == Track::Framed || pid.pes.len() < 19) {
            pid.pes.extend_from_slice(payload);
        }
        true
    }

    /// The last PES of each track, which a recording may cut short.
    pub(crate) fn finish(&mut self) -> bool {
        self.0.values_mut().all(|pid| !pid.open || close(pid, true))
    }
}

/// Whether the PES gathered for `pid` runs on from the one before and, on a
/// framed track, holds whole AAC frames.
fn close(pid: &mut Pid, last: bool) -> bool {
    let pes = &pid.pes;
    if pes.len() < 9 || pes[..3] != [0, 0, 1] {
        return last;
    }
    let stamp = match pes[7] >> 6 {
        3 => pes.get(14..19),
        2 => pes.get(9..14),
        _ => None,
    };
    if let Some(s) = stamp {
        let part = |i: usize| u64::from(s[i]);
        let at = (part(0) >> 1 & 7) << 30
            | part(1) << 22
            | (part(2) >> 1) << 15
            | part(3) << 7
            | part(4) >> 1;
        if let Some(before) = pid.last.replace(at) {
            // Where ffmpeg sees a jump. Parts joined end to end overlap by
            // less, which it passes on the same either way.
            if at + HERTZ / 10 < before || at > before + 10 * HERTZ {
                return false;
            }
        }
    }
    if pid.track != Track::Framed {
        return true;
    }
    let declared = usize::from(pes[4]) << 8 | usize::from(pes[5]);
    let end = if declared == 0 {
        pes.len()
    } else {
        6 + declared
    };
    let Some(mut frames) = pes.get(9 + usize::from(pes[8])..end) else {
        return last;
    };
    while !frames.is_empty() {
        // The ADTS sync word, then the length of the frame with its header.
        if frames.len() < 7 || frames[0] != 0xFF || frames[1] & 0xF6 != 0xF0 {
            return false;
        }
        let length = usize::from(frames[3] & 3) << 11
            | usize::from(frames[4]) << 3
            | usize::from(frames[5] >> 5);
        if length < 7 || length > frames.len() {
            return false;
        }
        frames = &frames[length..];
    }
    true
}

/// Whether every clock of `tracks` only runs on, never jumping, stepping back,
/// wrapping or restarting, and each framed track can be read without a parser.
/// The whole file is read. What cannot be read counts as not safe.
pub(crate) async fn reads_apart(
    path: &Path,
    tracks: &[(u16, Track)],
    control: &dyn BatchControl,
) -> bool {
    walk(path, tracks, control).await.unwrap_or(false)
}

async fn walk(
    path: &Path,
    tracks: &[(u16, Track)],
    control: &dyn BatchControl,
) -> std::io::Result<bool> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut head = Vec::new();
    (&mut file).take(64 * 1024).read_to_end(&mut head).await?;
    let Some((at, size)) = crate::completeness::first_packet(&head) else {
        return Ok(false);
    };
    file.seek(std::io::SeekFrom::Start(at as u64)).await?;
    let mut walk = Walk::new(tracks);
    let mut block = vec![0u8; size * 4096];
    loop {
        if control.should_cancel_current() || control.should_cancel_all() {
            return Ok(false);
        }
        let mut filled = 0;
        while filled < block.len() {
            match file.read(&mut block[filled..]).await? {
                0 => break,
                n => filled += n,
            }
        }
        for packet in block[..filled].chunks(size) {
            // The file may end inside the last packet's trailer.
            if packet.len() >= 188 && !walk.packet(&packet[..188]) {
                return Ok(false);
            }
        }
        if filled < block.len() {
            return Ok(walk.finish());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PID: u16 = 0x101;

    /// One AAC frame of `length` bytes.
    fn frame(length: usize) -> Vec<u8> {
        let mut f = vec![0u8; length];
        f[..6].copy_from_slice(&[
            0xFF,
            0xF1,
            0x50,
            0x80 | (length >> 11) as u8,
            (length >> 3) as u8,
            ((length & 7) << 5) as u8,
        ]);
        f
    }

    /// A PES at `ticks` holding `payload`, as packets.
    fn pes(ticks: u64, payload: &[u8], counter: &mut u8) -> Vec<[u8; 188]> {
        let t = ticks & ((1 << 33) - 1);
        let stamp = [
            0x21 | ((t >> 30) as u8 & 7) << 1,
            (t >> 22) as u8,
            ((t >> 15) as u8) << 1 | 1,
            (t >> 7) as u8,
            (t as u8) << 1 | 1,
        ];
        let length = (8 + payload.len()) as u16;
        let mut bytes = vec![0, 0, 1, 0xC0, (length >> 8) as u8, length as u8];
        bytes.extend([0x80, 0x80, 5]);
        bytes.extend(stamp);
        bytes.extend(payload);
        let mut packets = Vec::new();
        for (n, chunk) in bytes.chunks(182).enumerate() {
            let mut p = [0xFF; 188];
            *counter = (*counter + 1) & 15;
            let start = if n == 0 { 0x40 } else { 0 };
            p[..4].copy_from_slice(&[0x47, start | (PID >> 8) as u8, PID as u8, 0x30 | *counter]);
            let stuffing = 183 - chunk.len();
            p[4] = stuffing as u8;
            p[5] = 0;
            p[188 - chunk.len()..].copy_from_slice(chunk);
            packets.push(p);
        }
        packets
    }

    fn safe(track: Track, all: &[(u64, Vec<u8>)]) -> bool {
        let mut walk = Walk::new(&[(PID, track)]);
        let mut counter = 0;
        let taken = all
            .iter()
            .flat_map(|(t, payload)| pes(*t, payload, &mut counter))
            .all(|p| walk.packet(&p));
        taken && walk.finish()
    }

    fn at(ticks: &[u64]) -> Vec<(u64, Vec<u8>)> {
        ticks.iter().map(|&t| (t, frame(300))).collect()
    }

    #[test]
    fn a_clock_that_runs_on_is_safe_and_one_that_jumps_is_not() {
        let second = HERTZ;
        assert!(safe(
            Track::Picture,
            &at(&[second, second * 2, second * 11])
        ));
        for jump in [
            [second * 3, second * 2],
            // Restarted.
            [second * 1000, second * 10],
            // Wrapped.
            [(1 << 33) - 1000, 2600],
            [second, second * 20],
        ] {
            assert!(!safe(Track::Picture, &at(&jump)), "{jump:?}");
            assert!(!safe(Track::Sound, &at(&jump)), "{jump:?}");
        }
    }

    #[test]
    fn parts_joined_end_to_end_may_overlap_by_under_a_tenth_of_a_second() {
        for track in [Track::Picture, Track::Sound] {
            assert!(safe(track, &at(&[18_000, 18_000 - 7_200])));
            assert!(!safe(track, &at(&[18_000, 18_000 - 9_100])));
        }
    }

    #[test]
    fn a_frame_that_straddles_two_pes_packets_is_not_safe() {
        let two = [frame(300), frame(500)].concat();
        let whole = [(0, two.clone()), (4000, frame(200))];
        assert!(safe(Track::Framed, &whole));
        let straddled = [(0, two[..600].to_vec()), (4000, two[600..].to_vec())];
        assert!(!safe(Track::Framed, &straddled));
        assert!(safe(Track::Sound, &straddled));
        // The first frame whole and the second finished in the next packet.
        let late = [
            (0, two[..300].to_vec()),
            (2000, two[300..700].to_vec()),
            (4000, two[700..].to_vec()),
        ];
        assert!(!safe(Track::Framed, &late));
    }
}
