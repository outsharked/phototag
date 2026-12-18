//! `POST /faces`: finds the faces in a photo and describes each one as 128 numbers, so that faces
//! of the same person can be matched. Names are not this service's business.
//!
//! Two small models from the OpenCV Zoo (see `models/README.md`) run on the CPU: YuNet finds the
//! faces, SFace describes them. The steps around them follow OpenCV's `FaceDetectorYN` and
//! `FaceRecognizerSF`, so embeddings agree with OpenCV's.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{ensure, Context, Result};
use axum::{
    body::Bytes,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use image::{imageops::FilterType, RgbImage};
use phototag_common::{FacesResponse, FoundFace};
use serde_json::json;
use tract_onnx::prelude::*;

/// Changes whenever embeddings stop being comparable with earlier ones.
pub const MODEL: &str = "yunet-2023mar+sface-2021dec";

/// Photos are downscaled to this long edge before looking for faces.
const DETECT_EDGE: u32 = 1600;
const MIN_SCORE: f32 = 0.8;
/// Of two detections overlapping more than this, the better one is kept.
const MAX_OVERLAP: f32 = 0.3;
const STRIDES: [usize; 3] = [8, 16, 32];
/// The detector's input sides must be multiples of this.
const SIDE_MULTIPLE: usize = 32;

/// SFace's input: a square this size with the landmarks at [`TEMPLATE`].
const CROP: usize = 112;
const TEMPLATE: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

type Model = Arc<TypedRunnableModel>;

/// A detection, in pixels of the image it was found in.
#[derive(Debug, Clone, PartialEq)]
struct Detection {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    score: f32,
    landmarks: [[f32; 2]; 5],
}

/// The body is the image.
pub async fn faces_handler(body: Bytes) -> Response {
    let error =
        |status: StatusCode, e: String| (status, Json(json!({ "error": e }))).into_response();
    if body.is_empty() {
        return error(StatusCode::BAD_REQUEST, "empty request body".into());
    }
    let found = tokio::task::spawn_blocking(move || {
        let img = crate::resize::decode_oriented(&body)
            .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;
        // Frees the encoded photo before the models run.
        drop(body);
        find(&img.into_rgb8()).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))
    })
    .await;
    match found {
        Ok(Ok(faces)) => Json(faces).into_response(),
        Ok(Err((status, e))) => {
            tracing::warn!("could not look for faces: {e:#}");
            error(status, format!("{e:#}"))
        }
        Err(e) => {
            tracing::error!("looking for faces: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
        }
    }
}

/// Finds and describes the faces in a photo that is the right way up. Takes CPU time: call it off
/// the async threads.
pub fn find(img: &RgbImage) -> Result<FacesResponse> {
    let (width, height) = img.dimensions();
    ensure!(width > 0 && height > 0, "the image is empty");
    let long = width.max(height);
    let resized;
    let small = if long > DETECT_EDGE {
        let fit =
            |side: u32| ((side as f64 * DETECT_EDGE as f64 / long as f64).round() as u32).max(1);
        resized = image::imageops::resize(img, fit(width), fit(height), FilterType::Triangle);
        &resized
    } else {
        img
    };
    let (w, h) = (small.width() as f32, small.height() as f32);
    let faces = detect(small)?
        .into_iter()
        .map(|d| {
            let embedding = embed(small, &d.landmarks)?;
            Ok(FoundFace {
                x: d.x / w,
                y: d.y / h,
                w: d.w / w,
                h: d.h / h,
                score: d.score,
                landmarks: d.landmarks.map(|[x, y]| [x / w, y / h]),
                embedding,
            })
        })
        .collect::<Result<_>>()?;
    Ok(FacesResponse {
        model: MODEL.into(),
        width,
        height,
        faces,
    })
}

fn load(bytes: &[u8], height: usize, width: usize) -> Result<Model> {
    // YuNet's file notes the shapes for 640x640 throughout, but the model works at other sizes.
    tract_onnx::onnx()
        .with_ignore_value_info(true)
        .with_ignore_output_shapes(true)
        .model_for_read(&mut &bytes[..])?
        .with_input_fact(0, f32::fact([1, 3, height, width]).into())?
        .into_optimized()?
        .into_runnable()
}

/// The detector for one input size. Photos come in few shapes, so the last ones are kept.
fn detector(height: usize, width: usize) -> Result<Model> {
    const KEPT: usize = 8;
    static MODELS: OnceLock<Mutex<HashMap<(usize, usize), Model>>> = OnceLock::new();
    let models = MODELS.get_or_init(Default::default);
    let lock = || models.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = lock().get(&(height, width)) {
        return Ok(m.clone());
    }
    let model = load(include_bytes!("../models/yunet.onnx"), height, width)
        .context("loading the face detector")?;
    let mut kept = lock();
    if kept.len() >= KEPT {
        kept.clear();
    }
    kept.insert((height, width), model.clone());
    Ok(model)
}

fn embedder() -> Result<&'static Model> {
    static MODEL: OnceLock<Result<Model, String>> = OnceLock::new();
    MODEL
        .get_or_init(|| {
            load(include_bytes!("../models/sface.fp16.onnx"), CROP, CROP)
                .map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| anyhow::anyhow!("loading the face embedding model: {e}"))
}

fn detect(img: &RgbImage) -> Result<Vec<Detection>> {
    let pad = |side: u32| (side as usize).next_multiple_of(SIDE_MULTIPLE);
    let (rows, cols) = (pad(img.height()), pad(img.width()));
    // Blue, green, red planes of 0-255, black below and right of the photo.
    let plane = rows * cols;
    let mut input = vec![0f32; 3 * plane];
    for (x, y, p) in img.enumerate_pixels() {
        let at = y as usize * cols + x as usize;
        input[at] = p[2] as f32;
        input[plane + at] = p[1] as f32;
        input[2 * plane + at] = p[0] as f32;
    }
    let input = Tensor::from_shape(&[1, 3, rows, cols], &input)?;
    let out = detector(rows, cols)?.run(tvec!(input.into()))?;
    // Class score, face score, box and landmarks, each for the three strides.
    ensure!(
        out.len() == 12,
        "the face detector gave {} outputs",
        out.len()
    );

    let mut found = Vec::new();
    for (i, stride) in STRIDES.into_iter().enumerate() {
        let views =
            [0, 1, 2, 3].map(|kind| out[i + kind * STRIDES.len()].to_plain_array_view::<f32>());
        let [cls, obj, boxes, points] = views;
        let (cls, obj, boxes, points) = (cls?, obj?, boxes?, points?);
        let what = "the face detector's output";
        decode(
            stride,
            cols / stride,
            cls.as_slice().context(what)?,
            obj.as_slice().context(what)?,
            boxes.as_slice().context(what)?,
            points.as_slice().context(what)?,
            &mut found,
        );
    }
    Ok(best_of_overlapping(found))
}

/// Reads one stride's grid of predictions, `cols` wide.
fn decode(
    stride: usize,
    cols: usize,
    cls: &[f32],
    obj: &[f32],
    boxes: &[f32],
    points: &[f32],
    found: &mut Vec<Detection>,
) {
    let s = stride as f32;
    let cells = cls.iter().zip(obj);
    let shapes = boxes
        .as_chunks::<4>()
        .0
        .iter()
        .zip(points.as_chunks::<10>().0);
    for (i, ((cls, obj), (b, p))) in cells.zip(shapes).enumerate() {
        let score = (cls.clamp(0.0, 1.0) * obj.clamp(0.0, 1.0)).sqrt();
        if score.is_nan() || score < MIN_SCORE {
            continue;
        }
        let (c, r) = ((i % cols) as f32, (i / cols) as f32);
        let (w, h) = (b[2].exp() * s, b[3].exp() * s);
        found.push(Detection {
            x: (c + b[0]) * s - w / 2.0,
            y: (r + b[1]) * s - h / 2.0,
            w,
            h,
            score,
            landmarks: std::array::from_fn(|n| [(p[2 * n] + c) * s, (p[2 * n + 1] + r) * s]),
        });
    }
}

/// Non-maximum suppression: best first, without the ones overlapping a better one.
fn best_of_overlapping(mut found: Vec<Detection>) -> Vec<Detection> {
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Detection> = Vec::new();
    for d in found {
        if kept.iter().all(|k| overlap(k, &d) <= MAX_OVERLAP) {
            kept.push(d);
        }
    }
    kept
}

/// Intersection over union.
fn overlap(a: &Detection, b: &Detection) -> f32 {
    let w = ((a.x + a.w).min(b.x + b.w) - a.x.max(b.x)).max(0.0);
    let h = ((a.y + a.h).min(b.y + b.h) - a.y.max(b.y)).max(0.0);
    let both = w * h;
    both / (a.w * a.h + b.w * b.h - both)
}

fn embed(img: &RgbImage, landmarks: &[[f32; 2]; 5]) -> Result<Vec<f32>> {
    let crop = align(img, landmarks).context("the face's landmarks coincide")?;
    let input = Tensor::from_shape(&[1, 3, CROP, CROP], &crop)?;
    let out = embedder()?.run(tvec!(input.into()))?;
    let out = out[0].to_plain_array_view::<f32>()?;
    let length = out.iter().map(|v| v * v).sum::<f32>().sqrt();
    ensure!(
        length.is_finite() && length > 0.0,
        "the face embedding is not usable"
    );
    Ok(out.iter().map(|v| v / length).collect())
}

/// The turn, scale and shift `[a, b, tx, ty]` (`x' = ax - by + tx`, `y' = bx + ay + ty`) that
/// brings `from` closest to `to` by least squares. `None` when all of `from` is one point.
fn similarity(from: &[[f32; 2]; 5], to: &[[f32; 2]; 5]) -> Option<[f32; 4]> {
    let mean = |p: &[[f32; 2]; 5], i: usize| p.iter().map(|q| q[i]).sum::<f32>() / 5.0;
    let (fx, fy, tx, ty) = (mean(from, 0), mean(from, 1), mean(to, 0), mean(to, 1));
    let (mut dot, mut cross, mut spread) = (0.0, 0.0, 0.0);
    for (f, t) in from.iter().zip(to) {
        let (px, py, qx, qy) = (f[0] - fx, f[1] - fy, t[0] - tx, t[1] - ty);
        dot += px * qx + py * qy;
        cross += px * qy - py * qx;
        spread += px * px + py * py;
    }
    let (a, b) = (dot / spread, cross / spread);
    let usable = a.is_finite() && b.is_finite() && a * a + b * b > 0.0;
    usable.then_some([a, b, tx - (a * fx - b * fy), ty - (b * fx + a * fy)])
}

/// The face turned upright and scaled to [`CROP`], as red, green, blue planes of 0-255. Parts
/// outside the photo are black.
fn align(img: &RgbImage, landmarks: &[[f32; 2]; 5]) -> Option<Vec<f32>> {
    let [a, b, tx, ty] = similarity(landmarks, &TEMPLATE)?;
    let scale = a * a + b * b;
    let pixel = |x: i64, y: i64| -> [f32; 3] {
        let inside = x >= 0 && y >= 0 && x < img.width() as i64 && y < img.height() as i64;
        if inside {
            img.get_pixel(x as u32, y as u32).0.map(f32::from)
        } else {
            [0.0; 3]
        }
    };
    let mut out = vec![0f32; 3 * CROP * CROP];
    for row in 0..CROP {
        for col in 0..CROP {
            // Back from the crop to the photo, then bilinear.
            let (dx, dy) = (col as f32 - tx, row as f32 - ty);
            let (x, y) = ((a * dx + b * dy) / scale, (a * dy - b * dx) / scale);
            let (x0, y0) = (x.floor(), y.floor());
            let (right, down) = (x - x0, y - y0);
            let (x0, y0) = (x0 as i64, y0 as i64);
            let corners = [
                (pixel(x0, y0), (1.0 - right) * (1.0 - down)),
                (pixel(x0 + 1, y0), right * (1.0 - down)),
                (pixel(x0, y0 + 1), (1.0 - right) * down),
                (pixel(x0 + 1, y0 + 1), right * down),
            ];
            for channel in 0..3 {
                out[channel * CROP * CROP + row * CROP + col] =
                    corners.iter().map(|(p, weight)| p[channel] * weight).sum();
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detection(x: f32, score: f32) -> Detection {
        Detection {
            x,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            score,
            landmarks: [[0.0; 2]; 5],
        }
    }

    #[test]
    fn overlapping_detections_keep_the_best() {
        let kept = best_of_overlapping(vec![
            detection(0.0, 0.85),
            detection(1.0, 0.95),
            detection(50.0, 0.9),
        ]);
        assert_eq!(kept, [detection(1.0, 0.95), detection(50.0, 0.9)]);
    }

    #[test]
    fn similarity_recovers_a_turn_scale_and_shift() {
        let (a, b, tx, ty) = (1.5, -0.7, 12.0, -30.0);
        let moved = TEMPLATE.map(|[x, y]| [a * x - b * y + tx, b * x + a * y + ty]);
        let got = similarity(&TEMPLATE, &moved).unwrap();
        for (got, want) in got.into_iter().zip([a, b, tx, ty]) {
            assert!((got - want).abs() < 1e-3, "{got} != {want}");
        }
    }

    #[test]
    fn coinciding_landmarks_have_no_similarity() {
        assert_eq!(similarity(&[[3.0, 4.0]; 5], &TEMPLATE), None);
    }

    #[test]
    fn decode_reads_the_cell_position_and_skips_weak_ones() {
        // Two rows of two cells at stride 8; only the last is a face.
        let mut points = [0.0; 40];
        points[30] = 0.5;
        let mut found = Vec::new();
        decode(
            8,
            2,
            &[0.1, 0.1, f32::NAN, 1.0],
            &[1.0; 4],
            &[0.0; 16],
            &points,
            &mut found,
        );
        assert_eq!(found.len(), 1);
        let d = &found[0];
        assert_eq!((d.x, d.y, d.w, d.h), (4.0, 4.0, 8.0, 8.0));
        assert_eq!(d.landmarks[0], [12.0, 8.0]);
    }
}
