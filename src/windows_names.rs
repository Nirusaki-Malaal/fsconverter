use std::collections::{HashMap, HashSet};

use crate::ntfs_format::UpCaseTable;

const NAME_UNITS: usize = 255;

fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let port = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"));
    matches!(
        port,
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

fn utf16_prefix(name: &str, limit: usize) -> &str {
    let mut units = 0;
    for (index, ch) in name.char_indices() {
        units += ch.len_utf16();
        if units > limit {
            return &name[..index];
        }
    }
    name
}

fn clean_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|ch| match ch {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\\' | '/' | '\0' => '_',
            ch if ch < '\u{20}' => '_',
            _ => ch,
        })
        .collect();
    let clean = utf16_prefix(&clean, NAME_UNITS).trim_end_matches([' ', '.']);
    if clean.is_empty() {
        return "_unnamed".into();
    }
    if is_device_name(clean) {
        return format!(
            "_{}",
            utf16_prefix(clean, NAME_UNITS - 1).trim_end_matches([' ', '.'])
        );
    }
    clean.to_owned()
}

fn with_suffix(name: &str, serial: u64) -> String {
    let suffix = format!("_{serial}");
    let available = NAME_UNITS - suffix.len();
    if let Some((stem, ext)) = name.rsplit_once('.') {
        let ext_units = ext.encode_utf16().count() + 1;
        if !stem.is_empty() && ext_units < available {
            return format!(
                "{}{suffix}.{ext}",
                utf16_prefix(stem, available - ext_units)
            );
        }
    }
    format!("{}{suffix}", utf16_prefix(name, available))
}

pub fn sanitize_dir_names(
    names: &[String],
    upcase: &UpCaseTable,
    reserved: &HashSet<Vec<u16>>,
) -> (Vec<String>, Vec<(String, String)>) {
    let folded = |name: &str| upcase.fold_utf16(&name.encode_utf16().collect::<Vec<_>>());
    let mut used = reserved.clone();
    let mut next_serial = HashMap::new();
    let mut output = vec![None; names.len()];

    // Give already legal names priority over names that require sanitizing.
    for (index, original) in names.iter().enumerate() {
        if clean_name(original) == *original && used.insert(folded(original)) {
            output[index] = Some(original.clone());
        }
    }

    let mut renames = Vec::new();
    let output = names
        .iter()
        .zip(output)
        .map(|(original, assigned)| {
            if let Some(assigned) = assigned {
                return assigned;
            }
            let base = clean_name(original);
            let key = folded(&base);
            let chosen = if used.insert(key.clone()) {
                base
            } else {
                let serial = next_serial.entry(key).or_insert(1);
                loop {
                    let candidate = with_suffix(&base, *serial);
                    *serial += 1;
                    if !is_device_name(&candidate) && used.insert(folded(&candidate)) {
                        break candidate;
                    }
                }
            };
            renames.push((original.clone(), chosen.clone()));
            chosen
        })
        .collect();
    (output, renames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upcase() -> UpCaseTable {
        let bytes: Vec<u8> = (0..=u16::MAX)
            .flat_map(|unit| {
                let unit = if unit <= 127 {
                    (unit as u8).to_ascii_uppercase() as u16
                } else {
                    unit
                };
                unit.to_le_bytes()
            })
            .collect();
        UpCaseTable::from_bytes(&bytes)
    }

    #[test]
    fn preserves_legal_names_before_generating_collision_suffixes() {
        let names = [
            "A",
            "a",
            "a_1",
            "a?",
            "a_",
            "NUL .txt",
            "COM¹.log",
            "LPT²",
            "CONIN$",
            "dots. ",
        ]
        .map(str::to_owned);
        let (got, _) = sanitize_dir_names(&names, &upcase(), &HashSet::new());
        assert_eq!(
            got,
            [
                "A",
                "a_2",
                "a_1",
                "a__1",
                "a_",
                "_NUL .txt",
                "_COM¹.log",
                "_LPT²",
                "_CONIN$",
                "dots"
            ]
        );
    }

    #[test]
    fn suffix_stays_within_utf16_limit_and_keeps_surrogates_intact() {
        let name = format!("{}.x", "🎵".repeat(126));
        let (got, _) =
            sanitize_dir_names(&[name.clone(), name.clone()], &upcase(), &HashSet::new());
        assert_eq!(got[0], name);
        assert!(got[1].ends_with("_1.x"));
        assert!(got[1].encode_utf16().count() <= NAME_UNITS);
        assert_eq!(got[1].chars().filter(|&ch| ch == '🎵').count(), 125);
    }
}
