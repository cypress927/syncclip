//! Shared artwork for the executable, tray and window.
pub fn rgba(size: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut samples = [0u32; 4];
            for sy in 0..4 {
                for sx in 0..4 {
                    let point =
                        |i: u32, s: u32| (i as f32 + (s as f32 + 0.5) / 4.) * 64. / size as f32;
                    let (u, v) = (point(x, sx), point(y, sy));
                    let inside = |c: f32, w: f32, h: f32, r: f32| {
                        ((u - c).abs() - w + r)
                            .max(0.)
                            .hypot(((v - c).abs() - h + r).max(0.))
                            <= r
                    };
                    if inside(32., 32., 32., 15.) {
                        let sheet = |c| inside(c, 14., 16., 5.) && !inside(c, 9., 11., 2.);
                        let white = sheet(37.) || (sheet(26.) && !inside(37., 17., 19., 7.));
                        let rgb = if white {
                            [255, 255, 255]
                        } else {
                            [6, 134 - v as u32 / 3, 110 - v as u32 / 5]
                        };
                        for k in 0..3 {
                            samples[k] += rgb[k];
                        }
                        samples[3] += 1;
                    }
                }
            }
            let n = samples[3].max(1);
            pixels.extend([
                (samples[0] / n) as u8,
                (samples[1] / n) as u8,
                (samples[2] / n) as u8,
                (samples[3] * 255 / 16) as u8,
            ]);
        }
    }
    pixels
}
