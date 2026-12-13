use super::*;

fn png(w: u32, h: u32, color: ColorType, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, w, h);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(data)
        .unwrap();
    bytes
}

fn gray(w: u32, h: u32, ink: impl Fn(u32, u32) -> bool) -> Vec<u8> {
    let data: Vec<_> = (0..w * h)
        .map(|i| if ink(i % w, i / w) { 0 } else { 255 })
        .collect();
    png(w, h, ColorType::Grayscale, &data)
}

fn diff(a: Vec<u8>, b: Vec<u8>, tolerance: u8) -> Value {
    compare([a, b], tolerance, &CancellationToken::new()).unwrap()
}

#[test]
fn decode_rejects_oversize_truncated_corrupt_and_cancelled_frames() {
    let valid = gray(3, 3, |_, _| false);
    let mut bad = valid.clone();
    bad[12] ^= 1;
    for bytes in [
        bad,
        valid[..valid.len() - 8].to_vec(),
        gray(8193, 1, |_, _| false),
    ] {
        assert!(compare([valid.clone(), bytes], 0, &CancellationToken::new()).is_err());
    }
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(compare([valid.clone(), valid], 0, &cancel).is_err());
}

#[test]
fn tolerance_is_inclusive_and_invisible_colors_do_not_regress() {
    let a = png(2, 1, ColorType::Rgba, &[255, 0, 0, 0, 10, 10, 10, 255]);
    let b = png(2, 1, ColorType::GrayscaleAlpha, &[0, 0, 12, 255]);
    let matched = diff(a.clone(), b.clone(), 2);
    assert_eq!(matched["changed"], 0);
    assert_eq!(matched["peak"], 2);
    assert!(matched["bounds"].is_null());
    let changed = diff(a, b, 1);
    assert_eq!(changed["changed"], 1);
    assert_eq!(changed["bounds"]["x"], 1);
}

#[test]
fn unequal_frames_compare_the_union_not_blank_corners_or_scaled_pixels() {
    let result = diff(gray(4, 2, |_, _| false), gray(2, 4, |_, _| false), 255);
    assert_eq!(result["area"], 12);
    assert_eq!(result["changed"], 8);
    assert_eq!(result["removed"], 4);
    assert_eq!(result["added"], 4);
    assert_eq!(result["before"]["width"], 4);
    assert_eq!(result["after"]["height"], 4);
    let map = STANDARD
        .decode(result["heat"]["rgba"].as_str().unwrap())
        .unwrap();
    assert_eq!(&map[8..12], &[44, 160, 255, 255]);
    assert_eq!(&map[32..36], &[193, 79, 255, 255]);
    assert_eq!(map[63], 0);
}

#[test]
fn tiny_changes_survive_downsampling_and_keep_separate_exact_bounds() {
    let result = diff(
        gray(1200, 3, |_, _| false),
        gray(1200, 3, |x, y| y == 1 && matches!(x, 1 | 1160 | 1161)),
        0,
    );
    assert_eq!(result["groups"], 2);
    assert_eq!(result["regions"][0]["width"], 2);
    assert_eq!(result["regions"][0]["x"], 1160);
    assert_eq!(result["regions"][1]["count"], 1);
    let heat = STANDARD
        .decode(result["heat"]["rgba"].as_str().unwrap())
        .unwrap();
    assert_eq!(&heat[..4], &[255, 255, 32, 255]);
}

#[test]
fn newly_touched_edge_and_closed_gap_are_distinct_from_a_color_change() {
    let before = gray(30, 12, |x, y| {
        (4..8).contains(&y) && ((3..10).contains(&x) || (14..25).contains(&x))
    });
    let after = gray(30, 12, |x, y| (4..8).contains(&y) && x >= 3);
    let result = diff(before.clone(), after, 0);
    assert_eq!(result["clipping"], json!(["right"]));
    assert_eq!(result["joinedRows"], 4);
    assert_eq!(result["joinedColumns"], 0);
    let separated = gray(30, 12, |x, y| {
        (4..8).contains(&y) && ((3..11).contains(&x) || (13..25).contains(&x))
    });
    let result = diff(before, separated, 0);
    assert_eq!(result["joinedRows"], 0);
    assert_eq!(result["clipping"], json!([]));
}
