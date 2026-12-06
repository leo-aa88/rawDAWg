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
/// header, an entry outside the file, a non-square or non-PNG entry, or a PNG whose own size
/// differs from the size the directory gives.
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
        if png.len() < 24 || !png.starts_with(PNG_SIGNATURE) {
            return Err(format!("the {w} px entry is not a PNG"));
        }
        // IHDR is the first chunk: width and height at bytes 16..24
        let pw = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let ph = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        if (pw, ph) != (w, h) {
            return Err(format!("the directory says {w} px but the PNG is {pw}×{ph}"));
        }
        out.push(IcoEntry { size: w, png });
    }
    Ok(out)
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

    /// The first 24 bytes of a PNG of `w`×`h` (signature, IHDR length and type, size).
    fn png_head(w: u32, h: u32) -> Vec<u8> {
        let mut p = PNG_SIGNATURE.to_vec();
        p.extend_from_slice(&13u32.to_be_bytes());
        p.extend_from_slice(b"IHDR");
        p.extend_from_slice(&w.to_be_bytes());
        p.extend_from_slice(&h.to_be_bytes());
        p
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
        let png = png_head(32, 32);
        assert_eq!(entries(&ico_with(32, &png)).unwrap(), vec![IcoEntry { size: 32, png: &png }]);
        assert!(entries(&ico_with(16, &png)).unwrap_err().contains("says 16 px but the PNG is 32×32"));
        let mut truncated = ico_with(32, &png);
        truncated.truncate(30);
        assert!(entries(&truncated).unwrap_err().contains("outside the file"));
        let mut bmp = png.clone();
        bmp[1] = b'X';
        assert!(entries(&ico_with(32, &bmp)).unwrap_err().contains("not a PNG"));
        let mut oblong = ico_with(32, &png);
        oblong[7] = 16;
        assert!(entries(&oblong).unwrap_err().contains("not square"));
        let big = png_head(256, 256);
        assert_eq!(entries(&ico_with(0, &big)).unwrap()[0].size, 256, "a 0 in the directory means 256");
    }
}
