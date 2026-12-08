//! The original five-layer NNoM MNIST fixture evaluated by Rust Q7 kernels.
//!
//! Input and weights are prepared from the pinned graph by prepare_mnist.py.
//! Quantization truncates toward negative infinity, as in that NNoM build.

pub const WEIGHTS_BYTES: usize = 87_946;
pub const IMAGES_BYTES: usize = 7840;
pub const INPUTS: u32 = 40;
const FIRST_LAYER_BYTES: usize = 120;
const SECOND_LAYER_BYTES: usize = 24 * (108 + 1);
const THIRD_LAYER_BYTES: usize = 48 * (216 + 1);
const TILE_PIXELS: usize = 4;
const FINE_THIRD_PIXELS: usize = 2;
pub const EARLY_UNIT: u16 = 196usize.div_ceil(TILE_PIXELS) as u16;
const SECOND_END: u16 = EARLY_UNIT + 49usize.div_ceil(TILE_PIXELS) as u16;
const THIRD_END: u16 = SECOND_END + 16usize.div_ceil(TILE_PIXELS) as u16;
pub const FINAL_UNIT: u16 = THIRD_END + 1;
pub const REFINEMENT_MACS: u32 = 49*4*108*24 + 16*4*216*48 + 768*96 + 96*10;
pub const FINE_FINAL_UNIT: u16 = SECOND_END + 16usize.div_ceil(FINE_THIRD_PIXELS) as u16 + 1;

/// Number of fully committed tiles. This position identifies the next unit.
#[derive(Clone, Copy)]
pub struct Cursor(u16);

impl Cursor {
    pub fn completed(self) -> u16 { self.0 }

    pub fn remaining_fine_macs(self) -> u32 {
        let second_pixels = 49u32.saturating_sub(u32::from(self.0.saturating_sub(EARLY_UNIT))*4);
        let third_pixels = 16u32.saturating_sub(u32::from(self.0.saturating_sub(SECOND_END))*2);
        let classifier = u32::from(self.0 < FINE_FINAL_UNIT)*(768*96 + 96*10);
        second_pixels*4*108*24 + third_pixels*4*216*48 + classifier
    }
}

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
        self.first_pool(weights);
        Some(self.finish(weights))
    }

    fn first_pool(&mut self, weights: &[u8; WEIGHTS_BYTES]) {
        let mut data = &weights[..FIRST_LAYER_BYTES];
        let conv1 = Layer::read(&mut data, 9, 12, (5, 8));
        conv_pool(&self.pixels, 28, 1, &mut self.pool_a, &conv1);
    }

    pub fn begin_pixels(&mut self, weights: &[u8; WEIGHTS_BYTES], pixels: &[u8; 784]) -> Cursor {
        self.prepare(pixels);
        self.first_pool(weights);
        Cursor(EARLY_UNIT)
    }

    pub fn prepare(&mut self, pixels: &[u8; 784]) -> Cursor {
        for (value, &pixel) in self.pixels.iter_mut().zip(pixels) {
            *value = pixel as i8;
        }
        Cursor(0)
    }

    pub fn finish(&mut self, weights: &[u8; WEIGHTS_BYTES]) -> Prediction {
        let mut data = &weights[FIRST_LAYER_BYTES..];
        let conv2 = Layer::read(&mut data, 108, 24, (5, 9));
        let conv3 = Layer::read(&mut data, 216, 48, (3, 9));
        conv_pool(&self.pool_a, 14, 12, &mut self.pool_b, &conv2);
        conv_pool(&self.pool_b, 7, 24, &mut self.pool_a[..768], &conv3);
        summarize(&self.classifier(data))
    }

    fn classifier(&self, mut data: &[u8]) -> [i8; 10] {
        let dense1 = Layer::read(&mut data, 768, 96, (2, 9));
        let dense2 = Layer::read(&mut data, 96, 10, (1, 8));
        assert!(data.is_empty());
        let mut hidden = [0; 96];
        dense(&self.pool_a[..768], &mut hidden, &dense1);
        for value in &mut hidden {
            *value = (*value).max(0);
        }
        let mut scores = [0; 10];
        dense(&hidden, &mut scores, &dense2);
        softmax(&mut scores);
        scores
    }

    /// Execute one pooled tile or the final classifier in the original Q7 graph.
    pub fn step(&mut self, weights: &[u8; WEIGHTS_BYTES], cursor: &mut Cursor) -> Option<Prediction> {
        self.step_with_scores(weights, cursor).map(|(prediction, _)| prediction)
    }

    pub fn step_with_scores(&mut self, weights: &[u8; WEIGHTS_BYTES], cursor: &mut Cursor)
        -> Option<(Prediction, [i8; 10])>
    {
        self.step_tiled::<TILE_PIXELS>(weights, cursor)
    }

    pub fn step_fine(&mut self, weights: &[u8; WEIGHTS_BYTES], cursor: &mut Cursor) -> Option<Prediction> {
        self.step_fine_with_scores(weights, cursor).map(|(prediction, _)| prediction)
    }

    pub fn step_fine_with_scores(&mut self, weights: &[u8; WEIGHTS_BYTES], cursor: &mut Cursor)
        -> Option<(Prediction, [i8; 10])>
    {
        self.step_tiled::<FINE_THIRD_PIXELS>(weights, cursor)
    }

    fn step_tiled<const THIRD_PIXELS: usize>(&mut self, weights: &[u8; WEIGHTS_BYTES], cursor: &mut Cursor)
        -> Option<(Prediction, [i8; 10])>
    {
        let unit = cursor.0;
        let third_end = SECOND_END + 16usize.div_ceil(THIRD_PIXELS) as u16;
        let mut data: &[u8];
        let result = match unit {
            0..EARLY_UNIT => {
                data = &weights[..FIRST_LAYER_BYTES];
                let layer = Layer::read(&mut data, 9, 12, (5, 8));
                conv_pool_tile(&self.pixels, 28, 1, &mut self.pool_a, &layer, unit as usize, TILE_PIXELS);
                None
            }
            EARLY_UNIT..SECOND_END => {
                data = &weights[FIRST_LAYER_BYTES..][..SECOND_LAYER_BYTES];
                let layer = Layer::read(&mut data, 108, 24, (5, 9));
                conv_pool_tile(&self.pool_a, 14, 12, &mut self.pool_b, &layer,
                               (unit-EARLY_UNIT) as usize, TILE_PIXELS);
                None
            }
            unit if unit < third_end => {
                data = &weights[FIRST_LAYER_BYTES+SECOND_LAYER_BYTES..][..THIRD_LAYER_BYTES];
                let layer = Layer::read(&mut data, 216, 48, (3, 9));
                conv_pool_tile(&self.pool_b, 7, 24, &mut self.pool_a[..768], &layer,
                               (unit-SECOND_END) as usize, THIRD_PIXELS);
                None
            }
            unit if unit == third_end => {
                let scores = self.classifier(&weights[FIRST_LAYER_BYTES+SECOND_LAYER_BYTES+THIRD_LAYER_BYTES..]);
                Some((summarize(&scores), scores))
            }
            _ => panic!("inference cursor has already completed"),
        };
        cursor.0 += 1;
        result
    }

    /// The auxiliary head uses a fixed 2x2 spatial average of the first block.
    pub fn exit_features(&self) -> [i8; EXIT_FEATURES] {
        let mut features = [0; EXIT_FEATURES];
        for (index, feature) in features.iter_mut().enumerate() {
            let channel = index % 12;
            let row = index / (7 * 12);
            let column = (index / 12) % 7;
            let p = ((row * 2) * 14 + column * 2) * 12 + channel;
            let sum = [p, p + 12, p + 168, p + 180].into_iter()
                .map(|offset| i16::from(self.pool_a[offset])).sum::<i16>();
            *feature = (sum >> 2) as i8;
        }
        features
    }
}

pub const EXIT_FEATURES: usize = 7 * 7 * 12;
pub const EXIT_HEAD_BYTES: usize = 10 * (EXIT_FEATURES + 4);

/// Scores from the calibrated int8 head have a model-specific integer margin.
pub fn early_prediction(features: &[i8; EXIT_FEATURES], head: &[u8; EXIT_HEAD_BYTES]) -> Prediction {
    let (matrix, bias) = head.split_at(10 * EXIT_FEATURES);
    let mut logits: [i32; 10] = core::array::from_fn(|class| {
        let start = class * EXIT_FEATURES;
        let base = i32::from_le_bytes(bias[class * 4..][..4].try_into().unwrap());
        base + product(features, &matrix[start..][..EXIT_FEATURES])
    });
    let mut top = 0;
    let mut digest = 2_166_136_261u32;
    for (class, &logit) in logits.iter().enumerate() {
        if logit > logits[top] {
            top = class;
        }
        for byte in logit.to_le_bytes() {
            digest = (digest ^ u32::from(byte)).wrapping_mul(16_777_619);
        }
    }
    let best = logits[top];
    logits[top] = i32::MIN;
    let margin = best.saturating_sub(logits.into_iter().max().unwrap()) as u32;
    Prediction { label: top as u32, digest, margin }
}

fn product(input: &[i8], weights: &[u8]) -> i32 {
    input.iter().zip(weights).map(|(&x, &w)| i32::from(x) * i32::from(w as i8)).sum()
}

fn conv_pool(input: &[i8], size: usize, channels: usize, output: &mut [i8], layer: &Layer<'_>) {
    conv_pool_rows(input, size, channels, output, layer, 0);
}

fn conv_pool_tile(
    input: &[i8], size: usize, channels: usize, output: &mut [i8], layer: &Layer<'_>, tile: usize,
    pixels: usize,
) {
    let width = layer.bias.len();
    let start = tile * pixels;
    let end = (start + pixels).min(output.len() / width);
    conv_pool_rows(input, size, channels, &mut output[start*width..end*width], layer, start);
}

fn conv_pool_rows(
    input: &[i8], size: usize, channels: usize, output: &mut [i8], layer: &Layer<'_>, first: usize,
) {
    let pooled = size.div_ceil(2);
    let outputs = layer.bias.len();
    assert!(output.len() % outputs == 0 && first + output.len()/outputs <= pooled*pooled);
    for (i, pixel) in output.chunks_exact_mut(outputs).enumerate() {
        let index = first + i;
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
