#[cfg(test)]
mod tests {
    use crate::tools::recognition::FaceRecognitionService;
    use std::path::Path;

    #[tokio::test]
    async fn test_sample_image() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let models = root.join("models");

        let service = FaceRecognitionService::new_async(models.to_str().unwrap(), true)
            .await
            .unwrap();

        let img_path = root.join("test_data").join("face1.jpg");
        let img_path2 = root.join("test_data").join("face2.webp");

        println!("Testing image 1: {:?}", img_path);
        let img = image::open(&img_path).expect("Failed to open face1.jpg");
        let faces = service
            .detect_and_extract_faces_async(img.clone())
            .await
            .expect("Face extraction failed");
        assert!(!faces.is_empty(), "No face detected in face1.jpg");

        println!("Testing image 2: {:?}", img_path2);
        let img2 = image::open(&img_path2).expect("Failed to open face2.webp");
        let faces2 = service
            .detect_and_extract_faces_async(img2.clone())
            .await
            .expect("Face extraction failed");
        assert!(!faces2.is_empty(), "No face detected in face2.webp");

        let score =
            crate::model::people::cosine_similarity(&faces2[0].embedding, &faces[0].embedding);
        println!("Similarity Score: {:.4}", score);
        assert!(
            score > 0.6,
            "Expected same person (score > 0.6), got {:.4}",
            score
        );
    }

    #[tokio::test]
    async fn test_oversized_face_crop_is_detected() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let models = root.join("models");

        let service = FaceRecognitionService::new_async(models.to_str().unwrap(), true)
            .await
            .unwrap();

        let img_path = root.join("test_data").join("face1.jpg");
        let img = image::open(&img_path).expect("Failed to open face1.jpg");
        let faces = service
            .detect_and_extract_faces_async(img.clone())
            .await
            .expect("Face extraction failed");
        assert!(!faces.is_empty(), "No baseline face detected");

        let bbox = &faces[0].bbox;
        let crop_x = bbox.x1.max(0.0) as u32;
        let crop_y = bbox.y1.max(0.0) as u32;
        let crop_w = (bbox.x2 - bbox.x1).min(img.width() as f32 - crop_x as f32) as u32;
        let crop_h = (bbox.y2 - bbox.y1).min(img.height() as f32 - crop_y as f32) as u32;
        let oversized = img.crop_imm(crop_x, crop_y, crop_w.max(1), crop_h.max(1));

        let oversized_faces = service
            .detect_and_extract_faces_async(oversized)
            .await
            .expect("Oversized face extraction failed");

        assert!(
            !oversized_faces.is_empty(),
            "No face detected when the face fills the frame"
        );
    }

    #[tokio::test]
    async fn test_rolled_face_is_detected() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let models = root.join("models");

        let service = FaceRecognitionService::new_async(models.to_str().unwrap(), true)
            .await
            .unwrap();

        let img_path = root.join("test_data").join("face1.jpg");
        let img = image::open(&img_path).expect("Failed to open face1.jpg");
        let rotated = rotate_about_center_bilinear(
            &img.to_rgba8(),
            35.0_f32.to_radians(),
            image::Rgba([0, 0, 0, 0]),
        );

        let faces = service
            .detect_and_extract_faces_async(image::DynamicImage::ImageRgba8(rotated))
            .await
            .expect("Rolled face extraction failed");

        assert!(!faces.is_empty(), "No face detected in a rolled image");
    }

    fn rotate_about_center_bilinear(
        src: &image::RgbaImage,
        theta: f32,
        default: image::Rgba<u8>,
    ) -> image::RgbaImage {
        let (w, h) = src.dimensions();
        let mut out = image::RgbaImage::from_pixel(w, h, default);
        let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
        let (cos_t, sin_t) = (theta.cos(), theta.sin());

        for y in 0..h {
            for x in 0..w {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                let sx = dx * cos_t + dy * sin_t + cx;
                let sy = -dx * sin_t + dy * cos_t + cy;
                if sx >= 0.0 && sy >= 0.0 && sx < (w - 1) as f32 && sy < (h - 1) as f32 {
                    let x0 = sx.floor() as u32;
                    let y0 = sy.floor() as u32;
                    let fx = sx - x0 as f32;
                    let fy = sy - y0 as f32;
                    let p00 = src.get_pixel(x0, y0);
                    let p10 = src.get_pixel(x0 + 1, y0);
                    let p01 = src.get_pixel(x0, y0 + 1);
                    let p11 = src.get_pixel(x0 + 1, y0 + 1);
                    let mut px = [0u8; 4];
                    for c in 0..4 {
                        let v = p00[c] as f32 * (1.0 - fx) * (1.0 - fy)
                            + p10[c] as f32 * fx * (1.0 - fy)
                            + p01[c] as f32 * (1.0 - fx) * fy
                            + p11[c] as f32 * fx * fy;
                        px[c] = v.round().clamp(0.0, 255.0) as u8;
                    }
                    out.put_pixel(x, y, image::Rgba(px));
                }
            }
        }
        out
    }

    #[tokio::test]
    #[ignore]
    async fn test_external_face_image_is_detected() {
        let img_path = std::env::var("REDSEAT_FACE_TEST_IMAGE")
            .expect("Set REDSEAT_FACE_TEST_IMAGE to the image path to test");
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let models = root.join("models");

        let service = FaceRecognitionService::new_async(models.to_str().unwrap(), true)
            .await
            .unwrap();

        let img = image::open(&img_path).expect("Failed to open REDSEAT_FACE_TEST_IMAGE");
        let faces = service
            .detect_and_extract_faces_async(img)
            .await
            .expect("External face extraction failed");

        assert!(
            !faces.is_empty(),
            "No face detected in REDSEAT_FACE_TEST_IMAGE"
        );
    }

    /// The same faces on the GPU as on the CPU, and the time of each. Needs a `gpu`
    /// build. Run with
    /// `cargo test --features gpu --bin redseat-rust faces_gpu_match_cpu -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs a GPU"]
    async fn faces_gpu_match_cpu() {
        assert!(crate::tools::onnx::gpu_supported(), "no GPU in this build");
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let models = root.join("models");
        let images = [
            image::open(root.join("test_data").join("face1.jpg")).unwrap(),
            image::open(root.join("test_data").join("face2.webp")).unwrap(),
        ];
        let mut runs = Vec::new();
        for gpu in [false, true] {
            let started = std::time::Instant::now();
            let service = FaceRecognitionService::new_async(models.to_str().unwrap(), gpu)
                .await
                .unwrap();
            let loaded = started.elapsed();
            let started = std::time::Instant::now();
            let cpu = crate::tools::onnx::process_cpu_time();
            let mut faces = Vec::new();
            for _ in 0..10 {
                faces.clear();
                for image in &images {
                    faces.extend(
                        service
                            .detect_and_extract_faces_async(image.clone())
                            .await
                            .unwrap(),
                    );
                }
            }
            println!(
                "GPU {gpu}: loaded in {loaded:?}, 20 images in {:?}, CPU time {:?}, {} faces",
                started.elapsed(),
                crate::tools::onnx::process_cpu_time() - cpu,
                faces.len()
            );
            runs.push(faces);
        }
        assert_eq!(runs[0].len(), runs[1].len());
        for (cpu, gpu) in runs[0].iter().zip(&runs[1]) {
            let shift = (cpu.bbox.x1 - gpu.bbox.x1).abs() + (cpu.bbox.y1 - gpu.bbox.y1).abs();
            let similarity =
                crate::model::people::cosine_similarity(&cpu.embedding, &gpu.embedding);
            println!("box moved {shift:.2} px, embedding similarity {similarity:.5}");
            assert!(shift < 2.0);
            assert!(similarity > 0.99);
        }
    }
}
