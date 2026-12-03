//! Optional cross-vendor GPU scoring. OpenCV still owns ROI refinement and
//! action thresholds. There is no change to capture geometry or Lua's API.
use std::sync::OnceLock;

#[cfg(feature = "gpu-vision")]
mod context;
#[cfg(feature = "gpu-vision")]
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Mutex,
};

#[cfg(feature = "gpu-vision")]
const MAX_IMAGE_PIXELS: usize = 1_048_576;
#[cfg(feature = "gpu-vision")]
const MAX_TEMPLATE_PIXELS: usize = 4096;
#[cfg(feature = "gpu-vision")]
const MAX_WORK: usize = 128 * 1024 * 1024;

// 0=CPU, 1=automatic measured selection, 2=GPU (diagnostic override, still
// verifies correctness and falls back on unsupported hardware or errors).
fn mode() -> i32 {
    static MODE: OnceLock<i32> = OnceLock::new();
    *MODE.get_or_init(|| {
        if !cfg!(feature = "gpu-vision") {
            return 0;
        }
        match std::env::var("SCRCPYFORGE_CV_BACKEND").as_deref() {
            Ok("cpu") => 0,
            Ok("gpu") => 2,
            Ok("auto") | Err(_) => 1,
            Ok(value) => {
                tracing::warn!(%value, "unknown CV backend; using CPU");
                0
            }
        }
    })
}

pub(super) fn mode_name() -> &'static str {
    match mode() {
        1 => "auto",
        2 => "gpu",
        _ => "cpu",
    }
}

#[no_mangle]
extern "C" fn forge_gpu_backend_mode() -> i32 {
    mode()
}

#[cfg(feature = "gpu-vision")]
struct Image<'a> {
    bytes: &'a [u8],
    width: usize,
    height: usize,
    stride: usize,
    channels: usize,
}
#[cfg(feature = "gpu-vision")]
impl Image<'_> {
    fn pack(&self, target: &mut Vec<u32>) {
        target.clear();
        target.reserve(self.width * self.height);
        for row in 0..self.height {
            let start = row * self.stride;
            let data = &self.bytes[start..start + self.width * self.channels];
            if self.channels == 1 {
                target.extend(data.iter().map(|&v| u32::from(v)));
            } else {
                target.extend(
                    data.as_chunks::<3>()
                        .0
                        .iter()
                        .map(|v| u32::from_le_bytes([v[0], v[1], v[2], 0])),
                );
            }
        }
    }
}
#[cfg(feature = "gpu-vision")]
struct Job<'a> {
    image: Image<'a>,
    template: Image<'a>,
}
#[cfg(feature = "gpu-vision")]
impl Job<'_> {
    fn output_size(&self) -> (usize, usize) {
        (
            self.image.width - self.template.width + 1,
            self.image.height - self.template.height + 1,
        )
    }
}

#[cfg(feature = "gpu-vision")]
enum State {
    Uninitialized,
    Unavailable,
    Ready(Box<context::GpuContext>),
}
#[cfg(feature = "gpu-vision")]
static GPU: Mutex<State> = Mutex::new(State::Uninitialized);

pub(super) fn workspace_active() -> bool {
    #[cfg(feature = "gpu-vision")]
    {
        match GPU.try_lock() {
            Ok(state) => matches!(*state, State::Ready(_)),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(_) => false,
        }
    }
    #[cfg(not(feature = "gpu-vision"))]
    {
        false
    }
}

pub(super) fn release_idle_workspace() {
    #[cfg(feature = "gpu-vision")]
    if let Ok(mut state) = GPU.try_lock() {
        if matches!(&*state, State::Ready(ctx) if ctx.idle_for() >= std::time::Duration::from_secs(30))
        {
            // Called from maintenance, not an image worker. Holding the lock
            // through destruction prevents two GPU workspaces being alive.
            // Any arriving script uses CPU rather than waiting for teardown.
            *state = State::Uninitialized;
            tracing::debug!("released idle GPU vision workspace");
        }
    }
}

// Called only by the C++ bridge with live Mat pointers for the duration of
// the synchronous call. Return codes deliberately distinguish busy/small
// jobs from a lost or unavailable device so neither poisons other workloads.
#[no_mangle]
#[allow(clippy::too_many_arguments, unused_variables)]
unsafe extern "C" fn forge_gpu_score_map(
    image: *const u8,
    iw: i32,
    ih: i32,
    istride: i32,
    template: *const u8,
    tw: i32,
    th: i32,
    tstride: i32,
    channels: i32,
    output: *mut f32,
    count: usize,
    image_key: u64,
) -> i32 {
    #[cfg(not(feature = "gpu-vision"))]
    {
        0
    }
    #[cfg(feature = "gpu-vision")]
    {
        // FFI must not unwind into the C++ matcher, including on a driver bug.
        catch_unwind(AssertUnwindSafe(|| {
            if mode() == 0 {
                return 0;
            }
            if image.is_null()
                || template.is_null()
                || output.is_null()
                || !matches!(channels, 1 | 3)
                || iw <= 0
                || ih <= 0
                || tw <= 0
                || th <= 0
                || tw > iw
                || th > ih
                || istride < iw.saturating_mul(channels)
                || tstride < tw.saturating_mul(channels)
            {
                return -3;
            }
            let (iw, ih, tw, th, c) = (
                iw as usize,
                ih as usize,
                tw as usize,
                th as usize,
                channels as usize,
            );
            let (is, ts) = (istride as usize, tstride as usize);
            let expected = (iw - tw + 1).checked_mul(ih - th + 1);
            if iw.checked_mul(ih).is_none_or(|n| n > MAX_IMAGE_PIXELS)
                || tw
                    .checked_mul(th)
                    .is_none_or(|n| !(4..=MAX_TEMPLATE_PIXELS).contains(&n))
                || expected != Some(count)
                || count.checked_mul(tw * th).is_none_or(|n| n > MAX_WORK)
            {
                return -3;
            }
            let Some(image_len) = (ih - 1).checked_mul(is).and_then(|n| n.checked_add(iw * c))
            else {
                return -3;
            };
            let Some(template_len) = (th - 1).checked_mul(ts).and_then(|n| n.checked_add(tw * c))
            else {
                return -3;
            };
            // Validated dimensions/strides; the Mat owner holds these buffers
            // until this call returns, and output was allocated by the bridge.
            let job = Job {
                image: Image {
                    bytes: unsafe { std::slice::from_raw_parts(image, image_len) },
                    width: iw,
                    height: ih,
                    stride: is,
                    channels: c,
                },
                template: Image {
                    bytes: unsafe { std::slice::from_raw_parts(template, template_len) },
                    width: tw,
                    height: th,
                    stride: ts,
                    channels: c,
                },
            };
            // Mat::create may return uninitialized storage. Do not create a
            // reference to initialized f32 values until the GPU has written it.
            let output = unsafe {
                std::slice::from_raw_parts_mut(output.cast::<std::mem::MaybeUninit<f32>>(), count)
            };
            let mut state = match GPU.try_lock() {
                Ok(v) => v,
                Err(std::sync::TryLockError::WouldBlock) => return -1,
                Err(_) => return -2,
            };
            if matches!(*state, State::Uninitialized) {
                *state = match context::GpuContext::new() {
                    Ok(v) => State::Ready(Box::new(v)),
                    Err(error) => {
                        tracing::info!(%error,"GPU vision unavailable; using CPU");
                        State::Unavailable
                    }
                };
            }
            let State::Ready(ctx) = &mut *state else {
                return 0;
            };
            match ctx.score(&job, output, image_key) {
                Ok(true) => 1,
                Ok(false) => -3,
                Err(error) => {
                    tracing::warn!(%error,"GPU vision score failed; using CPU");
                    *state = State::Unavailable;
                    -2
                }
            }
        }))
        .unwrap_or(-2)
    }
}

#[cfg(all(test, feature = "gpu-vision"))]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn reference(
        image: &[u8],
        width: usize,
        template: &[u8],
        tw: usize,
        th: usize,
        channels: usize,
        x: usize,
        y: usize,
    ) -> f64 {
        let mut sums_i = [0.0; 3];
        let mut sums_t = [0.0; 3];
        let mut squares_i = 0.0;
        let mut squares_t = 0.0;
        let mut products = 0.0;
        for row in 0..th {
            for col in 0..tw {
                for c in 0..channels {
                    let i = image[((y + row) * width + x + col) * channels + c] as f64;
                    let t = template[(row * tw + col) * channels + c] as f64;
                    sums_i[c] += i;
                    sums_t[c] += t;
                    squares_i += i * i;
                    squares_t += t * t;
                    products += i * t;
                }
            }
        }
        let n = (tw * th) as f64;
        let vi = squares_i - sums_i.iter().map(|s| s * s / n).sum::<f64>();
        let vt = squares_t - sums_t.iter().map(|s| s * s / n).sum::<f64>();
        let cross = products
            - sums_i
                .iter()
                .zip(sums_t)
                .map(|(a, b)| a * b / n)
                .sum::<f64>();
        if vi <= 0.5 || vt <= 0.0 {
            0.0
        } else {
            cross / (vi * vt).sqrt()
        }
    }

    #[test]
    fn gpu_score_map_matches_reference_when_requested() {
        if std::env::var("SCRCPYFORGE_TEST_GPU").as_deref() != Ok("1") {
            return;
        }
        let mut gpu = context::GpuContext::new().expect("requested a real GPU test");
        for channels in [1, 3] {
            let (w, h, tw, th) = (426usize, 191usize, 20usize, 10usize);
            let mut image = vec![73u8; w * h * channels];
            for y in 20..h {
                for x in 30..w {
                    for c in 0..channels {
                        image[(y * w + x) * channels + c] =
                            ((x * 17 + y * 31 + c * 59 + (x * y) % 131) % 256) as u8;
                    }
                }
            }
            let mut template = Vec::new();
            for row in 43..43 + th {
                let start = (row * w + 151) * channels;
                template.extend_from_slice(&image[start..start + tw * channels]);
            }
            let job = Job {
                image: Image {
                    bytes: &image,
                    width: w,
                    height: h,
                    stride: w * channels,
                    channels,
                },
                template: Image {
                    bytes: &template,
                    width: tw,
                    height: th,
                    stride: tw * channels,
                    channels,
                },
            };
            let (ow, oh) = job.output_size();
            let mut scores = vec![std::mem::MaybeUninit::<f32>::uninit(); ow * oh];
            assert!(gpu.score(&job, &mut scores, 0).unwrap());
            for y in (0..oh).step_by(7) {
                for x in (0..ow).step_by(11) {
                    let expected = reference(&image, w, &template, tw, th, channels, x, y);
                    let actual = unsafe { scores[y * ow + x].assume_init() } as f64;
                    assert!(
                        (actual - expected).abs() < 0.002,
                        "{channels}ch at {x},{y}: {actual} vs {expected}"
                    );
                }
            }
            assert!(unsafe { scores[43 * ow + 151].assume_init() } > 0.999);
        }
    }
}
