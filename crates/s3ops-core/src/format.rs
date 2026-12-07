//! Display formatting for the file table (FIL-1).

use chrono::{DateTime, Local};

/// Binary units labeled like S3 Browser: `444.02 MB` = 444.02 × 1024² bytes.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

/// Type column: `MP4 File` from the extension, `File` without one.
pub fn file_type(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => format!("{} File", ext.to_uppercase()),
        _ => "File".to_owned(),
    }
}

/// Local time `YYYY-MM-DD HH:MM:SS` from Unix seconds.
pub fn local_time(unix_secs: i64) -> String {
    DateTime::from_timestamp(unix_secs, 0)
        .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_binary_units_with_two_decimals() {
        assert_eq!(human_size(0), "0 bytes");
        assert_eq!(human_size(1023), "1023 bytes");
        assert_eq!(human_size(1024), "1.00 KB");
        assert_eq!(human_size(465_588_879), "444.02 MB");
        assert_eq!(human_size(5 * 1024u64.pow(4)), "5.00 TB");
        assert_eq!(human_size(u64::MAX), "16384.00 PB");
    }

    #[test]
    fn type_from_extension() {
        assert_eq!(file_type("clip01.mp4"), "MP4 File");
        assert_eq!(file_type("archive.tar.gz"), "GZ File");
        assert_eq!(file_type("README"), "File");
        assert_eq!(file_type(".thumb"), "File");
        assert_eq!(file_type("trailing."), "File");
    }

    #[test]
    fn local_time_has_fixed_shape() {
        let text = local_time(1_765_000_000);
        assert_eq!(text.len(), 19);
        assert_eq!(&text[4..5], "-");
        assert_eq!(&text[13..14], ":");
    }
}
