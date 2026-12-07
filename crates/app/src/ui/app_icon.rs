//! The main window's icon (ADR 0014): the committed icon's 256 px entry, decoded.

use rawdawg_ui::app_icon;

/// The rawDAWg icon as window pixels. If it cannot be decoded (a broken commit the tests catch),
/// rawDAWg starts without an icon rather than not at all: the empty icon tells eframe to set none,
/// where `None` would show eframe's own logo instead.
pub(crate) fn window_icon() -> egui::IconData {
    let decoded = app_icon::png(256).ok_or_else(|| "no 256 px entry".to_owned()).and_then(|png| eframe::icon_data::from_png_bytes(png).map_err(|e| e.to_string()));
    match decoded {
        Ok(icon) => icon,
        Err(e) => {
            log::warn!("the rawDAWg icon could not be decoded ({e}); the window has no icon");
            egui::IconData::default()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_main_window_shows_the_rawdawg_icon() {
        let icon = super::super::native_options().viewport.icon.expect("the main window sets an icon");
        assert_eq!((icon.width, icon.height), (256, 256));
        let expected = image::load_from_memory(rawdawg_ui::app_icon::png(256).unwrap()).unwrap().into_rgba8();
        assert!(icon.rgba == expected.into_raw(), "the icon is the committed 256 px entry");
        assert!(icon.rgba.as_chunks::<4>().0.iter().any(|p| p[..3] != [0, 0, 0]), "not an empty or blank icon");
    }
}
