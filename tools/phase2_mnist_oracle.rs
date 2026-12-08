//! Host runner for the archived trunk and complete int8 graph.

#[allow(dead_code)]
#[path = "../firmware/src/mnist.rs"]
mod mnist;

use std::{env, fs, io::{self, Write}};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().collect();
    assert!(args.len() == 4 || args.len() == 5, "weights, Q7 pixels, features, [full predictions]");
    let weights = fs::read(&args[1])?;
    let weights: &[u8; mnist::WEIGHTS_BYTES] = weights.as_slice().try_into().unwrap();
    let pixels = fs::read(&args[2])?;
    assert!(!pixels.is_empty() && pixels.len() % 784 == 0);
    if args[3] == "--compare-tiles" {
        assert_eq!(args.len(), 4);
        let mut workspace = mnist::Workspace::new();
        for image in pixels.chunks_exact(784) {
            let mut cursor = workspace.prepare(image.try_into().unwrap());
            let full = loop {
                if let Some((_, scores)) = workspace.step_with_scores(weights, &mut cursor) {
                    break scores;
                }
            };
            let mut cursor = workspace.prepare(image.try_into().unwrap());
            let fine = loop {
                if let Some((_, scores)) = workspace.step_fine_with_scores(weights, &mut cursor) {
                    break scores;
                }
            };
            assert_eq!(full, fine);
        }
        println!("All ten output bytes matched for {} frozen images.", pixels.len()/784);
        return Ok(());
    }
    let mut features = io::BufWriter::new(fs::File::create(&args[3])?);
    let mut predictions = args.get(4).map(fs::File::create).transpose()?.map(io::BufWriter::new);
    let mut workspace = mnist::Workspace::new();
    for image in pixels.chunks_exact(784) {
        workspace.begin_pixels(weights, image.try_into().unwrap());
        features.write_all(&workspace.exit_features().map(|v| v as u8))?;
        if let Some(output) = &mut predictions {
            let p = workspace.finish(weights);
            for value in [p.label, p.digest, p.margin] {
                output.write_all(&value.to_le_bytes())?;
            }
        }
    }
    features.flush()?;
    if let Some(output) = &mut predictions {
        output.flush()?;
    }
    Ok(())
}
