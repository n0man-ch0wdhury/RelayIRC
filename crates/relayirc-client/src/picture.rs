//! Takes out of an image file what it tells besides the image: where and when
//! it was taken, with what, and sometimes a preview of what was cut off.
//!
//! The image itself is copied as it is, so it loses no quality.

use anyhow::{Context, Result, bail};

const DAMAGED: &str = "the file is damaged or cut off";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
/// What matters for how a PNG looks. Others could hold anything.
const PNG_CHUNKS: [&[u8; 4]; 18] = [
    b"IHDR", b"PLTE", b"IDAT", b"IEND", b"tRNS", b"gAMA", b"cHRM", b"sRGB", b"iCCP", b"sBIT",
    b"bKGD", b"pHYs", b"cICP", b"mDCV", b"cLLI", b"acTL", b"fcTL", b"fdAT",
];
const WEBP_CHUNKS: [&[u8; 4]; 7] = [
    b"VP8 ", b"VP8L", b"VP8X", b"ALPH", b"ANIM", b"ANMF", b"ICCP",
];

/// Fails if this is not an image that servers accept.
pub fn clean(file: Vec<u8>) -> Result<Vec<u8>> {
    if file.starts_with(b"\xff\xd8\xff") {
        clean_jpeg(&file)
    } else if file.starts_with(PNG) {
        clean_png(&file)
    } else if file.starts_with(b"RIFF") && file.get(8..12) == Some(b"WEBP") {
        clean_webp(&file)
    } else if file.starts_with(b"GIF87a") || file.starts_with(b"GIF89a") {
        // Cameras do not make these.
        Ok(file)
    } else {
        bail!("only PNG, JPEG, GIF and WebP images can be shared")
    }
}

fn take(file: &[u8], at: usize, length: usize) -> Result<&[u8]> {
    let end = at.checked_add(length).context(DAMAGED)?;
    file.get(at..end).context(DAMAGED)
}

fn clean_jpeg(file: &[u8]) -> Result<Vec<u8>> {
    let mut clean = vec![0xff, 0xd8];
    let mut at = 2;
    loop {
        let &[mark, marker] = take(file, at, 2)? else {
            bail!(DAMAGED)
        };
        if mark != 0xff {
            bail!(DAMAGED);
        }
        match marker {
            // Filler before a marker.
            0xff => {
                at += 1;
                continue;
            }
            // The end. Phones put videos and further images after it.
            0xd9 => {
                clean.extend([0xff, 0xd9]);
                return Ok(clean);
            }
            0x01 | 0xd0..=0xd7 => {
                clean.extend([mark, marker]);
                at += 2;
                continue;
            }
            _ => {}
        }
        let &[high, low] = take(file, at + 2, 2)? else {
            bail!(DAMAGED)
        };
        let length = usize::from(u16::from_be_bytes([high, low]));
        let segment = take(file, at, 2 + length)?;
        let content = segment.get(4..).context(DAMAGED)?;
        at += segment.len();
        let keep = match marker {
            0xe0 => content.starts_with(b"JFIF\0"),
            0xe2 => content.starts_with(b"ICC_PROFILE\0"),
            // How the colours are stored.
            0xee => content.starts_with(b"Adobe"),
            0xe1..=0xef | 0xfe => false,
            _ => true,
        };
        if keep {
            clean.extend(segment);
        } else if let Some(turned) = content.strip_prefix(b"Exif\0\0").and_then(orientation) {
            // Without this, photos would lie on their side.
            clean.extend(b"\xff\xe1\x00\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01");
            clean.extend([0, turned, 0, 0, 0, 0, 0, 0]);
        }
        if marker == 0xda {
            // The image follows, up to the next marker that is not part of it.
            let rest = &file[at..];
            let end = rest
                .windows(2)
                .position(|w| w[0] == 0xff && !matches!(w[1], 0 | 0xd0..=0xd7 | 0xff))
                .context(DAMAGED)?;
            clean.extend(&rest[..end]);
            at += end;
        }
    }
}

/// How to turn a photo, from 2 to 8, as noted in its EXIF data.
fn orientation(exif: &[u8]) -> Option<u8> {
    let little = exif.starts_with(b"II");
    let short = |at: usize| {
        let bytes = exif.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    };
    let (a, b) = (usize::from(short(4)?), usize::from(short(6)?));
    let directory = if little { b << 16 | a } else { a << 16 | b };
    let entries = usize::from(short(directory)?);
    let mut entries = (0..entries).map(|n| directory + 2 + n * 12);
    let entry = entries.find(|&entry| short(entry) == Some(0x0112))?;
    let turned = u8::try_from(short(entry + 8)?).ok()?;
    (2..=8).contains(&turned).then_some(turned)
}

fn clean_png(file: &[u8]) -> Result<Vec<u8>> {
    let mut clean = PNG.to_vec();
    let mut at = PNG.len();
    loop {
        let length = u32::from_be_bytes(take(file, at, 4)?.try_into()?) as usize;
        let name = take(file, at + 4, 4)?;
        // With its length, name and checksum.
        let chunk = take(file, at, length.checked_add(12).context(DAMAGED)?)?;
        at += chunk.len();
        if PNG_CHUNKS.iter().any(|known| *known == name) {
            clean.extend(chunk);
        }
        if name == b"IEND" {
            return Ok(clean);
        }
    }
}

fn clean_webp(file: &[u8]) -> Result<Vec<u8>> {
    let length = u32::from_le_bytes(take(file, 4, 4)?.try_into()?) as usize;
    let file = take(file, 0, length.checked_add(8).context(DAMAGED)?)?;
    let mut clean = b"RIFF\0\0\0\0WEBP".to_vec();
    let mut at = clean.len();
    while at < file.len() {
        let name = take(file, at, 4)?;
        let length = u32::from_le_bytes(take(file, at + 4, 4)?.try_into()?) as usize;
        let chunk = take(file, at, length.checked_add(8).context(DAMAGED)?)?;
        // Some programs leave out the filler at the very end.
        at += chunk.len() + length % 2;
        if !WEBP_CHUNKS.iter().any(|known| *known == name) {
            continue;
        }
        let start = clean.len();
        clean.extend(chunk);
        if length % 2 == 1 {
            clean.push(0);
        }
        if name == b"VP8X" {
            // It says that there is EXIF and XMP data.
            *clean.get_mut(start + 8).context(DAMAGED)? &= !0x0c;
        }
    }
    let length = u32::try_from(clean.len() - 8)?;
    clean[4..8].copy_from_slice(&length.to_le_bytes());
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(marker: u8, content: &[u8]) -> Vec<u8> {
        let length = u16::try_from(content.len() + 2).unwrap().to_be_bytes();
        [&[0xff, marker], &length[..], content].concat()
    }

    /// EXIF data as from a phone held upright.
    fn exif() -> Vec<u8> {
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x02\0".to_vec();
        exif.extend(b"\x0f\x01\x02\0\x04\0\0\0GPS!");
        exif.extend(b"\x12\x01\x03\0\x01\0\0\0\x06\0\0\0");
        exif.extend(b"\0\0\0\0");
        exif
    }

    fn jpeg() -> Vec<u8> {
        [
            b"\xff\xd8".to_vec(),
            segment(0xe0, b"JFIF\0abc"),
            segment(0xe1, &exif()),
            segment(0xe1, b"http://ns.adobe.com/xap/1.0/\0GPS!"),
            segment(0xe2, b"ICC_PROFILE\0abc"),
            segment(0xe2, b"MPF\0GPS!"),
            segment(0xed, b"Photoshop GPS!"),
            segment(0xfe, b"GPS!"),
            segment(0xdb, b"table"),
            segment(0xda, b"scan"),
            b"\x01\xff\x00\x02\xff\xd0\x03".to_vec(),
            segment(0xc4, b"more"),
            segment(0xda, b"scan"),
            b"\x04\xff\xd9GPS! and a video".to_vec(),
        ]
        .concat()
    }

    fn chunk(name: &[u8], content: &[u8]) -> Vec<u8> {
        let length = u32::try_from(content.len()).unwrap().to_be_bytes();
        [&length[..], name, content, b"sum!"].concat()
    }

    fn png() -> Vec<u8> {
        [
            PNG.to_vec(),
            chunk(b"IHDR", b"size"),
            chunk(b"eXIf", b"GPS!"),
            chunk(b"tEXt", b"GPS!"),
            chunk(b"IDAT", b"image"),
            chunk(b"IEND", b""),
            b"GPS!".to_vec(),
        ]
        .concat()
    }

    fn webp(chunks: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        for (name, content) in chunks {
            body.extend(*name);
            body.extend(u32::try_from(content.len()).unwrap().to_le_bytes());
            body.extend(*content);
            body.resize(body.len().next_multiple_of(2), 0);
        }
        let length = u32::try_from(body.len()).unwrap().to_le_bytes();
        [b"RIFF", &length[..], &body].concat()
    }

    #[test]
    fn only_the_image_is_left() {
        let turned = b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let expected = [
            b"\xff\xd8".to_vec(),
            segment(0xe0, b"JFIF\0abc"),
            segment(0xe1, &[b"Exif\0\0", &turned[..]].concat()),
            segment(0xe2, b"ICC_PROFILE\0abc"),
            segment(0xdb, b"table"),
            segment(0xda, b"scan"),
            b"\x01\xff\x00\x02\xff\xd0\x03".to_vec(),
            segment(0xc4, b"more"),
            segment(0xda, b"scan"),
            b"\x04\xff\xd9".to_vec(),
        ]
        .concat();
        assert_eq!(clean(jpeg()).unwrap(), expected);
        assert_eq!(clean(expected.clone()).unwrap(), expected);

        let expected = [
            PNG.to_vec(),
            chunk(b"IHDR", b"size"),
            chunk(b"IDAT", b"image"),
            chunk(b"IEND", b""),
        ]
        .concat();
        assert_eq!(clean(png()).unwrap(), expected);

        let full = webp(&[
            (b"VP8X", b"\x1c........."),
            (b"VP8 ", b"odd"),
            (b"EXIF", b"GPS!"),
            (b"XMP ", b"GPS"),
        ]);
        let expected = webp(&[(b"VP8X", b"\x10........."), (b"VP8 ", b"odd")]);
        assert_eq!(clean(full).unwrap(), expected);
    }

    #[test]
    fn other_files_and_damaged_ones_are_refused() {
        for file in [&b""[..], b"<svg/>", b"%PDF", b"\xff\xd8", b"RIFF0000WAVE"] {
            assert!(clean(file.to_vec()).is_err());
        }
        let webp = webp(&[(b"VP8X", b""), (b"VP8 ", b"x")]);
        assert!(clean(webp.clone()).is_err());
        for file in [jpeg(), png(), webp] {
            for end in 0..file.len() {
                let _ = clean(file[..end].to_vec());
                let mut wrong = file.clone();
                wrong[end] = 0xff;
                let _ = clean(wrong);
            }
        }
    }
}
