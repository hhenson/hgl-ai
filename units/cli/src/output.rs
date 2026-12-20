/// Format bytes like `numfmt --to=iec`: `16G`, `512M`, `1.5G`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
    let mut unit = None;
    let mut value = bytes as f64;
    for u in UNITS {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = Some(u);
    }
    let Some(u) = unit else {
        return bytes.to_string();
    };
    if value.fract() == 0.0 {
        format!("{value:.0}{u}")
    } else if value < 10.0 {
        format!("{:.1}{u}", (value * 10.0).ceil() / 10.0)
    } else {
        format!("{:.0}{u}", value.ceil())
    }
}

#[test]
fn formatting() {
    assert_eq!(format_size(16 << 30), "16G");
    assert_eq!(format_size(512 << 20), "512M");
    assert_eq!(format_size(3 << 29), "1.5G");
    assert_eq!(format_size(1000), "1000");
    assert_eq!(format_size((100 << 20) + 1), "101M");
}
