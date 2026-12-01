//! Installed font families for the Settings font picker.
//!
//! Electron's build does the same job in `electron/main/system-fonts.ts` through
//! a native helper. The shell reads the Windows font key directly: one value per
//! installed face, named like `Segoe UI (TrueType)` / `Arial Bold (TrueType)`,
//! so the entries are de-duplicated down to a family list.
//!
//! This is deliberately dependency-light rather than a `fontdb` tree walk: the
//! renderer only needs family names to offer in a picker, and a missing family
//! simply falls back to the bundled default.

/// Strips the ` (TrueType)` / ` (OpenType)` suffix and known face-style words so
/// `Arial Bold` and `Arial` collapse into one family. Families whose own name
/// ends in a style word (e.g. "Bold" is not a family on its own here) lose that
/// word; the picker showing `Arial` twice would be worse.
#[cfg(windows)]
pub fn installed_font_families() -> Vec<String> {
    use std::collections::BTreeSet;
    use winreg::enums::HKEY_LOCAL_MACHINE;
    use winreg::RegKey;

    const STYLE_WORDS: &[&str] = &[
        "thin", "extralight", "ultralight", "light", "semilight", "demilight", "book", "regular",
        "normal", "medium", "semibold", "demibold", "bold", "extrabold", "ultrabold", "black",
        "heavy", "italic", "oblique", "condensed", "narrow", "expanded", "wide", "retina",
    ];

    let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts")
    else {
        return Vec::new();
    };

    let mut families = BTreeSet::new();
    for (name, _value) in key.enum_values().flatten() {
        let base = name
            .rsplit_once(" (")
            .map(|(head, _)| head)
            .unwrap_or(name.as_str());
        let mut words: Vec<&str> = base.split_whitespace().collect();
        while words.len() > 1 {
            let last = words.last().map(|word| word.to_ascii_lowercase());
            match last {
                Some(word) if STYLE_WORDS.contains(&word.as_str()) => {
                    words.pop();
                }
                _ => break,
            }
        }
        let family = words.join(" ");
        // Vendor-prefixed internal faces (`@` vertical variants) are not families.
        if !family.is_empty() && !family.starts_with('@') {
            families.insert(family);
        }
    }
    families.into_iter().collect()
}

#[cfg(not(windows))]
pub fn installed_font_families() -> Vec<String> {
    Vec::new()
}
