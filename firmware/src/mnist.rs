//! The original five-layer NNoM MNIST fixture evaluated by Rust Q7 kernels.
//!
//! Input and weights are prepared from the pinned graph by prepare_mnist.py.
//! Quantization truncates toward negative infinity, as in that NNoM build.

pub const WEIGHTS_BYTES: usize = 87_946;
pub const IMAGES_BYTES: usize = 7840;
pub const INPUTS: u32 = 40;

#[derive(Debug, PartialEq, Eq)]
pub struct Prediction {
    pub label: u32,
    pub digest: u32,
    pub margin: u32,
}

pub struct Workspace {
    pixels: [i8; 784],
    pool_a: [i8; 2352],
    pool_b: [i8; 1176],
}

struct Layer<'a> {
    weights: &'a [u8],
    bias: &'a [u8],
    bias_shift: u32,
    out_shift: u32,
}

impl<'a> Layer<'a> {
    fn read(blob: &mut &'a [u8], width: usize, outputs: usize, shifts: (u32, u32)) -> Self {
        let (weights, tail) = blob.split_at(width * outputs);
        let (bias, rest) = tail.split_at(outputs);
        *blob = rest;
        Self { weights, bias, bias_shift: shifts.0, out_shift: shifts.1 }
    }

    fn bias(&self, channel: usize) -> i32 {
        i32::from(self.bias[channel] as i8) << self.bias_shift
    }

    fn quantize(&self, sum: i32) -> i8 {
        (sum >> self.out_shift).clamp(-128, 127) as i8
    }
}

impl Workspace {
    pub const fn new() -> Self {
        Self { pixels: [0; 784], pool_a: [0; 2352], pool_b: [0; 1176] }
    }

    pub fn predict(
        &mut self, weights: &[u8; WEIGHTS_BYTES], images: &[u8; IMAGES_BYTES], index: u32,
    ) -> Option<Prediction> {
        if index >= INPUTS {
            return None;
        }
        let offset = index as usize % 10 * 784;
        let variant = index / 10;
        for (i, pixel) in self.pixels.iter_mut().enumerate() {
            let (row, col) = (i / 28, i % 28);
            let masked = match variant {
                1 => (7..19).contains(&col),
                2 => (7..19).contains(&row),
                3 => (19..38).contains(&(row + col)),
                _ => false,
            };
            *pixel = if masked { i8::MIN } else { images[offset + i] as i8 };
        }
        let mut data = &weights[..];
        let conv1 = Layer::read(&mut data, 9, 12, (5, 8));
        let conv2 = Layer::read(&mut data, 108, 24, (5, 9));
        let conv3 = Layer::read(&mut data, 216, 48, (3, 9));
        let dense1 = Layer::read(&mut data, 768, 96, (2, 9));
        let dense2 = Layer::read(&mut data, 96, 10, (1, 8));
        assert!(data.is_empty());
        conv_pool(&self.pixels, 28, 1, &mut self.pool_a, &conv1);
        conv_pool(&self.pool_a, 14, 12, &mut self.pool_b, &conv2);
        conv_pool(&self.pool_b, 7, 24, &mut self.pool_a[..768], &conv3);
        let mut hidden = [0; 96];
        dense(&self.pool_a[..768], &mut hidden, &dense1);
        for value in &mut hidden {
            *value = (*value).max(0);
        }
        let mut scores = [0; 10];
        dense(&hidden, &mut scores, &dense2);
        softmax(&mut scores);
        Some(summarize(&scores))
    }
}

fn product(input: &[i8], weights: &[u8]) -> i32 {
    input.iter().zip(weights).map(|(&x, &w)| i32::from(x) * i32::from(w as i8)).sum()
}

fn conv_pool(input: &[i8], size: usize, channels: usize, output: &mut [i8], layer: &Layer<'_>) {
    let pooled = size.div_ceil(2);
    let outputs = layer.bias.len();
    assert_eq!(output.len(), pooled * pooled * outputs);
    for (index, pixel) in output.chunks_exact_mut(outputs).enumerate() {
        let (py, px) = (index / pooled * 2, index % pooled * 2);
        for (channel, value) in pixel.iter_mut().enumerate() {
            let weight = &layer.weights[channel * 9 * channels..][..9 * channels];
            let mut max = 0;
            for y in py..(py + 2).min(size) {
                for x in px..(px + 2).min(size) {
                    let mut sum = layer.bias(channel);
                    for ky in usize::from(y == 0)..(size - y + 1).min(3) {
                        for kx in usize::from(x == 0)..(size - x + 1).min(3) {
                            let start = ((y + ky - 1) * size + (x + kx - 1)) * channels;
                            let filter = (ky * 3 + kx) * channels;
                            sum += product(&input[start..][..channels], &weight[filter..][..channels]);
                        }
                    }
                    max = max.max(sum);
                }
            }
            *value = layer.quantize(max);
        }
    }
}

fn dense(input: &[i8], output: &mut [i8], layer: &Layer<'_>) {
    let full = output.len() / 4 * 4;
    for (index, value) in output.iter_mut().enumerate() {
        let width = input.len();
        // The pinned local fast kernel restarts its bias pointer for leftover rows.
        let bias = if index < full { index } else { index - full };
        let sum = product(input, &layer.weights[index * width..][..width]) + layer.bias(bias);
        *value = layer.quantize(sum);
    }
}

fn softmax(scores: &mut [i8; 10]) {
    let base = i32::from(*scores.iter().max().unwrap()) - 8;
    let weight = |value: i8| {
        let delta = i32::from(value) - base;
        if delta > 0 { 1 << delta } else { 0 }
    };
    let scale = (1 << 20) / scores.iter().map(|&value| weight(value)).sum::<i32>();
    for value in scores {
        let delta = i32::from(*value) - base;
        *value = if delta > 0 { (scale >> (13 - delta)).min(127) as i8 } else { 0 };
    }
}

fn summarize(scores: &[i8; 10]) -> Prediction {
    let mut top = 0;
    let mut digest = 2_166_136_261u32;
    for (index, &score) in scores.iter().enumerate() {
        digest = (digest ^ u32::from(score as u8)).wrapping_mul(16_777_619);
        if score > scores[top] {
            top = index;
        }
    }
    let second = scores.iter().enumerate().filter(|&(index, _)| index != top)
        .map(|(_, &score)| score).max().unwrap();
    Prediction { label: top as u32, digest, margin: (i32::from(scores[top]) - i32::from(second)) as u32 }
}
