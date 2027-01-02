//! What a camera wrote about a picture (EXIF), for a picture that's saved over.
//!
//! Only parts that are known are taken over, into a new block. The rest can
//! hold the picture as it was: a thumbnail, or a preview in the maker's own
//! notes. Somebody who blacked something out mustn't find it there.

/// IFD0: words, camera, date, stars, resolution.
const PICTURE: &[(u16, u16)] = &[(0x010E, 0x0110), (0x011A, 0x011B), (0x0128, 0x0128), (0x0131, 0x0132), (0x013B, 0x013B), (0x4746, 0x4746), (0x4749, 0x4749), (0x8298, 0x8298), (0x9C9B, 0x9C9F)];
/// How it was taken. Not its size, or places in it: those can have changed.
const TAKEN: &[(u16, u16)] = &[(0x829A, 0x829A), (0x829D, 0x829D), (0x8822, 0x8822), (0x8827, 0x8827), (0x8830, 0x8835), (0x9000, 0x9000), (0x9003, 0x9004), (0x9010, 0x9012), (0x9201, 0x920A), (0x9286, 0x9286), (0x9290, 0x9292), (0xA001, 0xA001), (0xA217, 0xA217), (0xA300, 0xA301), (0xA401, 0xA40A), (0xA40C, 0xA40C), (0xA430, 0xA435)];
const PLACE: &[(u16, u16)] = &[(0, 31)];
const TAKEN_AT: u16 = 0x8769;
const PLACE_AT: u16 = 0x8825;

/// JPEG has room for 64 KB.
const MOST: usize = 60_000;
/// Longer than any words somebody writes there. What's longer could be anything,
/// so it isn't taken over, and that's said.
const LONGEST: usize = 4_000;

#[derive(Clone, Copy)]
struct Tiff<'a> {
    b: &'a [u8],
    little: bool,
}

/// A tag, its type, how many, and the bytes of its value.
type Entry<'a> = (u16, u16, u32, std::borrow::Cow<'a, [u8]>);

impl<'a> Tiff<'a> {
    fn open(b: &'a [u8]) -> Option<Tiff<'a>> {
        let little = match b.get(..4)? {
            b"II*\0" => true,
            b"MM\0*" => false,
            _ => return None,
        };
        Some(Tiff { b, little })
    }

    fn u16(&self, at: usize) -> Option<u16> {
        let v = self.b.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.little { u16::from_le_bytes(v) } else { u16::from_be_bytes(v) })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let v = self.b.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.little { u32::from_le_bytes(v) } else { u32::from_be_bytes(v) })
    }

    /// Where a list that's pointed to by `tag` starts.
    fn below(&self, at: usize, tag: u16) -> Option<usize> {
        let n = self.u16(at)? as usize;
        let e = (0..n).map(|i| at + 2 + i * 12).find(|&e| self.u16(e) == Some(tag))?;
        Some(self.u32(e + 8)? as usize)
    }

    /// The wanted entries of a list. One that's broken is left out.
    fn list(&self, at: usize, want: &[(u16, u16)]) -> Option<Vec<Entry<'a>>> {
        let n = self.u16(at)? as usize;
        let one = |e: usize| {
            let (tag, kind, count) = (self.u16(e)?, self.u16(e + 2)?, self.u32(e + 4)?);
            let size = match kind {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 => 4,
                5 | 10 | 12 => 8,
                _ => return None,
            };
            let len = (count as usize).checked_mul(size).filter(|l| (1..=MOST).contains(l))?;
            let from = if len <= 4 { e + 8 } else { self.u32(e + 8)? as usize };
            let value = self.b.get(from..from.checked_add(len)?)?;
            want.iter().any(|w| (w.0..=w.1).contains(&tag)).then_some((tag, kind, count, value.into()))
        };
        let mut seen = std::collections::HashSet::new();
        Some((0..n).filter_map(|i| one(at + 2 + i * 12)).filter(|e| seen.insert(e.0)).collect())
    }

    /// Everything that's known: about the picture, how it was taken, where.
    fn known(&self) -> Option<[Vec<Entry<'a>>; 3]> {
        let first = self.u32(4)? as usize;
        let below = |tag, want| self.below(first, tag).and_then(|at| self.list(at, want)).unwrap_or_default();
        Some([self.list(first, PICTURE)?, below(TAKEN_AT, TAKEN), below(PLACE_AT, PLACE)])
    }

    fn put16(&self, out: &mut Vec<u8>, v: u16) {
        out.extend(if self.little { v.to_le_bytes() } else { v.to_be_bytes() });
    }

    fn put32(&self, out: &mut Vec<u8>, v: u32) {
        out.extend(if self.little { v.to_le_bytes() } else { v.to_be_bytes() });
    }

    /// Writes a list at the end of `out`, its long values after it.
    fn put(&self, out: &mut Vec<u8>, mut list: Vec<Entry>) {
        list.sort_by_key(|e| e.0);
        let mut far = Vec::new();
        let after = out.len() + 2 + list.len() * 12 + 4;
        self.put16(out, list.len() as u16);
        for (tag, kind, count, value) in &list {
            self.put16(out, *tag);
            self.put16(out, *kind);
            self.put32(out, *count);
            if value.len() <= 4 {
                out.extend(&value[..]);
                out.extend(&[0; 4][value.len()..]);
            } else {
                self.put32(out, (after + far.len()) as u32);
                far.extend(&value[..]);
                far.extend(&[0; 1][..value.len() % 2]);
            }
        }
        // No list after this one: that's where a thumbnail would be.
        self.put32(out, 0);
        out.append(&mut far);
    }
}

/// What can be kept of a picture's details, for one that's the right way up.
/// Nothing in it worth keeping: empty. None: it couldn't be read.
pub fn keep(exif: &[u8]) -> Option<Vec<u8>> {
    let t = Tiff::open(exif)?;
    let [mut top, taken, place] = t.known()?.map(|l| l.into_iter().filter(|e| e.3.len() <= LONGEST).collect::<Vec<_>>());
    let lists = [(TAKEN_AT, taken), (PLACE_AT, place)];
    if top.is_empty() && lists.iter().all(|l| l.1.is_empty()) {
        return Some(Vec::new());
    }
    let mut out = exif[..4].to_vec();
    t.put32(&mut out, 0);
    for (tag, list) in lists {
        if !list.is_empty() {
            let mut at = Vec::new();
            t.put32(&mut at, out.len() as u32);
            t.put(&mut out, list);
            top.push((tag, 4, 1, at.into()));
        }
    }
    let mut at = Vec::new();
    t.put32(&mut at, out.len() as u32);
    out[4..8].copy_from_slice(&at);
    t.put(&mut out, top);
    (out.len() <= MOST).then_some(out)
}

/// Whether a kept block says where the picture was taken.
pub fn has_place(kept: &[u8]) -> bool {
    Tiff::open(kept).and_then(|t| t.below(t.u32(4)? as usize, PLACE_AT)).is_some()
}

pub const DETAILS: &str = "its camera details (date, place)";

/// What a picture's file holds that isn't taken over when it's saved over.
pub fn left_out(file: &[u8], exif: Option<&[u8]>, xmp: Option<&[u8]>) -> Vec<&'static str> {
    const MAKERS_NOTES: u16 = 0x927C;
    let notes = |t: Tiff| t.below(t.below(t.u32(4)? as usize, TAKEN_AT)?, MAKERS_NOTES);
    let x = String::from_utf8_lossy(xmp.unwrap_or_default());
    let set = |name: &str| x.split(name).skip(1).any(|r| r.trim_start_matches(['=', '"', '\'', '>', ' ']).starts_with(['1', '2', '3', '4', '5']));
    // Cameras write "no stars" themselves.
    let words = set("xmp:Rating") || x.contains("<dc:subject") || x.contains("<dc:description") || png_words(file);
    [
        (exif.is_some_and(|e| keep(e).is_none()), DETAILS),
        (exif.and_then(Tiff::open).and_then(|t| t.known()).is_some_and(|l| l.iter().flatten().any(|e| e.3.len() > LONGEST)), "a very long text in its camera details"),
        (exif.and_then(Tiff::open).and_then(notes).is_some(), "the camera maker's own notes"),
        (words, "a caption, keywords or stars written into it"),
        (set("MotionPhoto") || set("MicroVideo"), "its motion clip"),
        (x.contains("hdrgm:") || x.contains("HDRGainMap"), "its extra HDR brightness"),
    ]
    .into_iter()
    .filter_map(|(is, what)| is.then_some(what))
    .collect()
}

/// Text in a PNG that somebody may miss. Most programs sign theirs, and those
/// don't count.
fn png_words(file: &[u8]) -> bool {
    let Some(mut rest) = file.strip_prefix(b"\x89PNG\r\n\x1a\n") else { return false };
    while let Some((len, kind)) = rest.get(..4).zip(rest.get(4..8)) {
        let len = u32::from_be_bytes(len.try_into().unwrap()) as usize;
        let Some(body) = len.checked_add(8).and_then(|end| rest.get(8..end)) else { return false };
        if [b"tEXt", b"zTXt", b"iTXt"].iter().any(|k| kind == *k) {
            let name = body.split(|b| *b == 0).next().unwrap_or_default();
            if ["title", "author", "description", "comment", "copyright", "parameters", "prompt", "workflow"].iter().any(|n| name.eq_ignore_ascii_case(n.as_bytes())) {
                return true;
            }
        }
        rest = rest.get(len + 12..).unwrap_or_default();
    }
    false
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A block as a phone writes it, with the old picture in two places.
    pub fn from_a_phone(little: bool) -> Vec<u8> {
        let t = Tiff { b: &[], little };
        let n16 = |v: u16| { let mut o = Vec::new(); t.put16(&mut o, v); o };
        let n32 = |v: &[u32]| { let mut o = Vec::new(); v.iter().for_each(|v| t.put32(&mut o, *v)); o };
        let mut out = if little { b"II*\0".to_vec() } else { b"MM\0*".to_vec() };
        t.put32(&mut out, 0);
        let taken = out.len() as u32;
        t.put(&mut out, vec![
            (0x829A, 5, 1, n32(&[1, 250]).into()),
            (0x9003, 2, 20, b"2026:07:04 18:30:00\0"[..].into()),
            (0x927C, 7, 24, b"OLD PICTURE maker's note"[..].into()),
            (0xA434, 2, 8, b"A lens!\0"[..].into()),
        ]);
        let place = out.len() as u32;
        t.put(&mut out, vec![(1, 2, 2, b"N\0"[..].into()), (2, 5, 3, n32(&[50, 1, 27, 1, 0, 1]).into())]);
        let first = out.len() as u32;
        out[4..8].copy_from_slice(&n32(&[first]));
        t.put(&mut out, vec![
            (0x010F, 2, 6, b"Maker\0"[..].into()),
            (0x0112, 3, 1, n16(6).into()),
            (0x4746, 3, 1, n16(4).into()),
            (TAKEN_AT, 4, 1, n32(&[taken]).into()),
            (PLACE_AT, 4, 1, n32(&[place]).into()),
        ]);
        // The list after it: a thumbnail.
        let (next, thumb) = (first as usize + 2 + 5 * 12, out.len() as u32);
        out[next..next + 4].copy_from_slice(&n32(&[thumb]));
        t.put(&mut out, vec![(0x0201, 4, 1, n32(&[thumb + 30]).into()), (0x0202, 4, 1, n32(&[21]).into())]);
        out.extend(b"OLD PICTURE thumbnail");
        out
    }

    /// What's in a block: the value of each tag, from all its lists.
    pub fn read(exif: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let t = Tiff::open(exif).unwrap();
        let first = t.u32(4).unwrap() as usize;
        let all: &[(u16, u16)] = &[(0, u16::MAX)];
        let lists = [Some(first), t.below(first, TAKEN_AT), t.below(first, PLACE_AT)];
        let mut v: Vec<_> = lists.into_iter().flatten().flat_map(|at| t.list(at, all).unwrap()).filter(|e| ![TAKEN_AT, PLACE_AT].contains(&e.0)).map(|e| (e.0, e.3.into_owned())).collect();
        v.sort();
        v
    }

    #[test]
    fn what_a_camera_wrote_is_kept_without_the_old_picture() {
        for little in [true, false] {
            let was = from_a_phone(little);
            assert!(was.windows(11).filter(|w| w == b"OLD PICTURE").count() == 2);
            let now = keep(&was).unwrap();
            let want: Vec<_> = read(&was).into_iter().filter(|e| ![0x0112, 0x927C].contains(&e.0)).collect();
            assert_eq!(read(&now), want);
            assert_eq!(want.len(), 7);
            assert!(!now.windows(11).any(|w| w == b"OLD PICTURE"));
            assert_eq!(image::metadata::Orientation::from_exif_chunk(&now), None);
            // No second list.
            let t = Tiff::open(&now).unwrap();
            let first = t.u32(4).unwrap() as usize;
            assert_eq!(t.u32(first + 2 + 12 * t.u16(first).unwrap() as usize), Some(0));
            assert_eq!(keep(&now).unwrap(), now, "the same the second time");
        }
    }

    #[test]
    fn a_very_long_text_isnt_taken_over_and_thats_said() {
        let t = Tiff { b: &[], little: true };
        let with = |tag: u16, n: usize| {
            let mut out = b"II*\0\x08\0\0\0".to_vec();
            t.put(&mut out, vec![(0x010F, 2, 6, b"Maker\0"[..].into()), (tag, 2, n as u32, vec![b'x'; n].into())]);
            out
        };
        let (fits, long) = (with(0x010E, 4000), with(0x010E, 4001));
        assert_eq!(read(&keep(&fits).unwrap()), read(&fits));
        assert!(left_out(b"", Some(&fits), None).is_empty());
        assert_eq!(read(&keep(&long).unwrap()), [(0x010F, b"Maker\0".to_vec())], "the rest stays");
        assert_eq!(left_out(b"", Some(&long), None), ["a very long text in its camera details"]);
        // One that's never taken over isn't missed.
        assert!(left_out(b"", Some(&with(0x0100, 4001)), None).is_empty());
        // The same below, where a person's own comment and the place are.
        for (list, tag) in [(TAKEN_AT, 0x9286), (PLACE_AT, 0x001B)] {
            let with = |n: usize| {
                let mut out = b"II*\0\0\0\0\0".to_vec();
                t.put(&mut out, vec![(tag, 7, n as u32, vec![b'x'; n].into())]);
                let first = (out.len() as u32).to_le_bytes();
                out[4..8].copy_from_slice(&first);
                t.put(&mut out, vec![(0x010F, 2, 6, b"Maker\0"[..].into()), (list, 4, 1, 8u32.to_le_bytes().to_vec().into())]);
                out
            };
            assert_eq!(read(&keep(&with(4000)).unwrap()), read(&with(4000)));
            assert_eq!(read(&keep(&with(4001)).unwrap()), [(0x010F, b"Maker\0".to_vec())], "{tag:x}");
            assert_eq!(left_out(b"", Some(&with(4001)), None), ["a very long text in its camera details"], "{tag:x}");
        }
    }

    #[test]
    fn a_broken_block_never_panics() {
        assert_eq!(keep(b"not one"), None);
        assert_eq!(keep(b"II*\0\x08\0\0\0\0\0\0\0\0\0"), Some(Vec::new()));
        for little in [true, false] {
            let was = from_a_phone(little);
            for n in 0..was.len() {
                let _ = keep(&was[..n]);
                for v in [0, 1, 127, 255] {
                    let mut b = was.clone();
                    b[n] = v;
                    let _ = keep(&b);
                }
            }
        }
    }

    #[test]
    fn what_is_left_out_is_named() {
        let of = |xmp: &str| left_out(b"", None, Some(xmp.as_bytes()));
        let (words, clip, hdr) = ("a caption, keywords or stars written into it", "its motion clip", "its extra HDR brightness");
        for (xmp, want) in [
            ("", vec![]),
            (r#"<x xmp:Rating="0" xmp:CreateDate="2026"/>"#, vec![]),
            ("<xmp:Rating>0</xmp:Rating>", vec![]),
            (r#"<x xmp:Rating="4"/>"#, vec![words]),
            ("<xmp:Rating>5</xmp:Rating>", vec![words]),
            ("<dc:subject><rdf:Bag><rdf:li>trip", vec![words]),
            ("<dc:description><rdf:Alt>", vec![words]),
            (r#"<x GCamera:MotionPhoto="0"/>"#, vec![]),
            (r#"<x GCamera:MotionPhoto="1"/>"#, vec![clip]),
            (r#"<x GCamera:MicroVideo="1" hdrgm:Version="1.0"/>"#, vec![clip, hdr]),
            ("<apdi:AuxiliaryImageType>urn:com:apple:photo:2020:aux:HDRGainMap", vec![hdr]),
        ] {
            assert_eq!(of(xmp), want, "{xmp}");
        }
        let phone = from_a_phone(true);
        assert_eq!(left_out(b"", Some(&phone), None), ["the camera maker's own notes"]);
        assert_eq!(left_out(b"", Some(&keep(&phone).unwrap()), None), [""; 0]);
        assert_eq!(left_out(b"", Some(b"broken"), None), [DETAILS]);
        assert!(has_place(&keep(&phone).unwrap()) && !has_place(b""));
    }

    #[test]
    fn text_in_a_png_is_noticed() {
        let png = |name: &[u8]| {
            let mut f = b"\x89PNG\r\n\x1a\n".to_vec();
            for (kind, body) in [(b"IHDR", &[0; 13][..]), (b"tEXt", &[name, b"\0words"].concat())] {
                f.extend((body.len() as u32).to_be_bytes());
                f.extend(kind);
                f.extend(body);
                f.extend([0; 4]);
            }
            f
        };
        for (name, is) in [("Comment", true), ("parameters", true), ("Software", false)] {
            let f = png(name.as_bytes());
            assert_eq!(png_words(&f), is, "{name}");
            (0..f.len()).for_each(|n| { png_words(&f[..n]); });
        }
        assert!(!png_words(b"\x89PNG\r\n\x1a\n\xff\xff\xff\xfftEXt"));
    }
}
