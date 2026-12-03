//! Reproducible, non-interactive CPU/GPU comparison with fixed image data.
use super::*;
use std::time::Instant;

fn sample(x: u32, y: u32, c: u32) -> u8 {
    // Spatially correlated deterministic texture, closer to a UI than
    // independent random noise. Different channels have different structure.
    let mut v = (x / 4).wrapping_mul(0x9e37_79b9)
        ^ (y / 4).wrapping_mul(0x85eb_ca6b)
        ^ c.wrapping_mul(0xc2b2_ae35);
    v ^= v >> 16;
    v = v.wrapping_mul(0x045d_9f3b);
    (32 + (v % 192)) as u8
}

#[test]
#[ignore = "explicit performance run; set SCRCPYFORGE_CV_BACKEND=cpu/auto/gpu"]
fn vision_backend_benchmark() -> Result<()> {
    for (width, height, tw, th, channels) in [
        (120, 96, 60, 28, 3),
        (720, 322, 34, 16, 3),
        (1280, 574, 60, 28, 3),
        (1280, 720, 52, 55, 3),
        (1280, 720, 128, 80, 3),
        (1280, 720, 52, 55, 1),
        (1920, 1080, 80, 50, 3),
    ] {
        let mut picture = Vec::with_capacity((width * height * channels) as usize);
        for y in 0..height {
            for x in 0..width {
                for c in 0..channels {
                    picture.push(sample(x, y, c));
                }
            }
        }
        let x = (width - tw) / 2;
        let y = (height - th) / 3;
        let mut template = Vec::new();
        for row in y..y + th {
            let start = ((row * width + x) * channels) as usize;
            let end = start + (tw * channels) as usize;
            // Avoid benchmarking only exact-copy perfect-score early exits.
            template.extend(picture[start..end].iter().enumerate().map(|(i, &v)| {
                if ((i.wrapping_mul(73)) ^ (i >> 3)) % 5 == 0 {
                    v.saturating_sub(3)
                } else {
                    v.saturating_add(3)
                }
            }));
        }
        let native = [NativeTemplate {
            data: template.as_ptr(),
            width: tw as i32,
            height: th as i32,
        }];
        let run = || {
            run_native_data(
                &picture,
                width,
                height,
                width * channels,
                &native,
                0.95,
                None,
                true,
                false,
                8,
                channels as i32,
            )
        };
        let expected = ((x + tw / 2) as i32, (y + th / 2) as i32);
        let first = run()?;
        assert_eq!(first.len(), 1, "{width}x{height}/{tw}x{th}");
        assert_eq!((first[0].x, first[0].y), expected);
        let mut ms = Vec::new();
        for _ in 0..20 {
            let start = Instant::now();
            let result = run()?;
            ms.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(result.len(), 1);
            assert_eq!((result[0].x, result[0].y), expected);
            assert!((result[0].confidence - first[0].confidence).abs() < 0.001);
        }
        ms.sort_by(f64::total_cmp);
        eprintln!(
            "{width}x{height} {tw}x{th} c{channels}: p50={:.3}ms p95={:.3}ms score={:.5} {:?}",
            ms[ms.len() / 2],
            ms[18],
            first[0].confidence,
            vision_acceleration()
        );
        // An absent target must remain absent on the same backend; otherwise
        // performance numbers would hide a recognition regression.
        let negative = picture.iter().map(|&v| 255u8 - v).collect::<Vec<_>>();
        let misses = run_native_data(
            &negative,
            width,
            height,
            width * channels,
            &native,
            0.95,
            None,
            true,
            false,
            8,
            channels as i32,
        )?;
        assert!(
            misses.is_empty(),
            "negative frame falsely matched at {width}x{height}"
        );
    }
    Ok(())
}
