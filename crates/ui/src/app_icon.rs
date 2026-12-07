//! The rawDAWg application icon (ADR 0014).
//!
//! One committed file, `assets/icons/favicon.ico`, made by `cargo xtask icon --source <png>` from
//! the owner's 256×256 master. Every icon rawDAWg shows or installs is one of its entries: the
//! window icon, the icon resource in `rawdawg.exe`, the MSI's icon and the deb's hicolor PNGs.
//! Entries are PNG-compressed (the ICO form Windows has read since Vista).

/// The committed ICO file.
pub const ICO: &[u8] = include_bytes!("../../../assets/icons/favicon.ico");

/// The sizes the ICO holds, smallest first: the Windows shell sizes plus the hicolor ones.
pub const SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

/// The Win32 resource id of the icon group compiled into `rawdawg.exe` (`crates/app/build.rs`).
/// The first icon group is the one Explorer and shortcuts show.
pub const RESOURCE_ID: u16 = 1;

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// One image of an ICO file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IcoEntry<'a> {
    /// Width and height in pixels (ICO entries here are square).
    pub size: u32,
    /// The entry's PNG file.
    pub png: &'a [u8],
}

/// The entries of a PNG-compressed ICO file, in file order. Refuses anything else: a bad
/// header, an entry outside the file, a non-square or non-PNG entry, a PNG whose chunks do not
/// run from IHDR to an IEND at its very end (a truncated or padded image), or one whose own size
/// differs from the size the directory gives.
///
/// This is an index of the file and checks the PNG structure only (no CRCs, no pixels): where an
/// image must be shown or installed, decode it (the window icon does; `xtask` decodes every entry
/// before packaging).
pub fn entries(ico: &[u8]) -> Result<Vec<IcoEntry<'_>>, String> {
    if ico.len() < 6 || ico[..4] != [0, 0, 1, 0] {
        return Err("not an ICO file (bad header)".into());
    }
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    if count == 0 {
        return Err("the ICO file holds no image".into());
    }
    let dir_end = 6 + 16 * count;
    if ico.len() < dir_end {
        return Err(format!("the ICO directory lists {count} images but the file ends at byte {}", ico.len()));
    }
    let mut out = Vec::with_capacity(count);
    for e in ico[6..dir_end].as_chunks::<16>().0 {
        let dim = |b: u8| if b == 0 { 256 } else { u32::from(b) };
        let (w, h) = (dim(e[0]), dim(e[1]));
        if w != h {
            return Err(format!("an entry is {w}×{h}, not square"));
        }
        let len = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
        let offset = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
        let png = offset.checked_add(len).and_then(|end| ico.get(offset..end)).ok_or_else(|| format!("the {w} px entry lies outside the file"))?;
        if !png.starts_with(PNG_SIGNATURE) {
            return Err(format!("the {w} px entry is not a PNG"));
        }
        let (pw, ph) = png_size(png).map_err(|e| format!("the {w} px entry: {e}"))?;
        if (pw, ph) != (w, h) {
            return Err(format!("the directory says {w} px but the PNG is {pw}×{ph}"));
        }
        out.push(IcoEntry { size: w, png });
    }
    Ok(out)
}

/// A PNG's size from its IHDR, after walking its chunks: IHDR first, every chunk inside the
/// data, IEND last and ending the data.
fn png_size(png: &[u8]) -> Result<(u32, u32), String> {
    let be32 = |at: usize| png.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let mut at = PNG_SIGNATURE.len();
    let mut size = None;
    loop {
        let (Some(len), Some(kind)) = (be32(at), png.get(at + 4..at + 8)) else {
            return Err("the PNG is truncated (no IEND chunk)".into());
        };
        let end = at.checked_add(12 + len as usize).filter(|&end| end <= png.len()).ok_or("the PNG is truncated (a chunk runs past its end)")?;
        match (size, kind) {
            (None, b"IHDR") if len == 13 => size = be32(at + 8).zip(be32(at + 12)),
            (None, _) => return Err("the PNG does not start with IHDR".into()),
            (Some(_), b"IHDR") => return Err("the PNG has two IHDR chunks".into()),
            (Some(s), b"IEND") => {
                return if end == png.len() { Ok(s) } else { Err("the PNG has data after IEND".into()) };
            }
            _ => {}
        }
        at = end;
    }
}

/// The committed icon's PNG at `size` pixels, if the ICO holds that size.
pub fn png(size: u32) -> Option<&'static [u8]> {
    entries(ICO).ok()?.into_iter().find(|e| e.size == size).map(|e| e.png)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-entry ICO around `png`, claiming `size` in its directory.
    fn ico_with(size: u8, png: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 1, 0, 1, 0, size, size, 0, 0, 1, 0, 32, 0];
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&22u32.to_le_bytes());
        out.extend_from_slice(png);
        out
    }

    #[test]
    fn the_committed_icon_holds_every_size_once_as_a_png_of_that_size() {
        let sizes: Vec<u32> = entries(ICO).expect("the committed ICO parses").iter().map(|e| e.size).collect();
        assert_eq!(sizes, SIZES, "exactly the planned sizes, smallest first");
        for s in SIZES {
            assert!(png(s).is_some(), "{s} px entry");
        }
        assert_eq!(png(20), None, "no size the ICO lacks");
    }

    #[test]
    fn a_malformed_icon_is_refused_with_what_is_wrong() {
        assert!(entries(b"").unwrap_err().contains("bad header"));
        assert!(entries(&[0, 0, 2, 0, 1, 0]).unwrap_err().contains("bad header"), "a cursor file is not an icon");
        assert!(entries(&[0, 0, 1, 0, 0, 0]).unwrap_err().contains("no image"));
        assert!(entries(&[0, 0, 1, 0, 2, 0]).unwrap_err().contains("lists 2 images"));
        // a complete, decodable 32 px image (the committed one), then broken copies of it
        let png = png(32).unwrap();
        assert_eq!(entries(&ico_with(32, png)).unwrap(), vec![IcoEntry { size: 32, png }]);
        assert!(entries(&ico_with(16, png)).unwrap_err().contains("says 16 px but the PNG is 32×32"));
        for cut in [24, 33, png.len() / 2, png.len() - 12, png.len() - 1] {
            let err = entries(&ico_with(32, &png[..cut])).unwrap_err();
            assert!(err.contains("truncated"), "{cut} of {} bytes: {err}", png.len());
        }
        let mut padded = png.to_vec();
        padded.extend_from_slice(b"junk");
        assert!(entries(&ico_with(32, &padded)).unwrap_err().contains("data after IEND"));
        let mut no_ihdr = png.to_vec();
        no_ihdr[12..16].copy_from_slice(b"IDAT");
        assert!(entries(&ico_with(32, &no_ihdr)).unwrap_err().contains("does not start with IHDR"));
        let mut truncated_ico = ico_with(32, png);
        truncated_ico.truncate(30);
        assert!(entries(&truncated_ico).unwrap_err().contains("outside the file"));
        let mut bmp = png.to_vec();
        bmp[1] = b'X';
        assert!(entries(&ico_with(32, &bmp)).unwrap_err().contains("not a PNG"));
        let mut oblong = ico_with(32, png);
        oblong[7] = 16;
        assert!(entries(&oblong).unwrap_err().contains("not square"));
        assert_eq!(entries(&ico_with(0, super::png(256).unwrap())).unwrap()[0].size, 256, "a 0 in the directory means 256");
    }
}
