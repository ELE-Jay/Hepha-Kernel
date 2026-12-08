//! Rust int8 execution of the archived acoustic classification graph.
//!
//! The coefficient extractor binds this implementation to a fixed TFLite graph.
//! The two convolution/pool passes use valid padding and stride-two max pooling.

pub const INPUT_BYTES: usize = 960;
pub const INPUTS: usize = 4;

pub struct Layer {
    pub weights: &'static [i8],
    pub bias: &'static [i32],
    pub multiplier: &'static [i32],
    pub shift: &'static [i32],
    pub zero_in: i32,
    pub zero_out: i32,
    pub minimum: i32,
}

pub struct Network {
    pub depthwise: Layer,
    pub conv: Layer,
    pub hidden: Layer,
    pub logits: Layer,
    pub softmax_weights: &'static [u32; 256],
}

pub struct Workspace {
    first: [i8; 14 * 15 * 16],
    second: [i8; 6 * 6 * 16],
}

impl Workspace {
    pub const fn new() -> Self {
        Self { first: [0; 14 * 15 * 16], second: [0; 6 * 6 * 16] }
    }

    pub fn predict(&mut self, net: &Network, input: &[u8; INPUT_BYTES]) -> [i8; 3] {
        for (pixel, channels) in self.first.chunks_exact_mut(16).enumerate() {
            let (y, x) = (pixel / 15 * 2, pixel % 15 * 2);
            for (channel, value) in channels.iter_mut().enumerate() {
                let mut best = i32::MIN;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let mut sum = net.depthwise.bias[channel];
                        for ky in 0..3 {
                            for kx in 0..3 {
                                let i = (y + dy + ky) * 32 + x + dx + kx;
                                let c = (ky * 3 + kx) * 16 + channel;
                                sum += (i32::from(input[i] as i8) - net.depthwise.zero_in)
                                    * i32::from(net.depthwise.weights[c]);
                            }
                        }
                        best = best.max(sum);
                    }
                }
                *value = net.depthwise.quantize(channel, best);
            }
        }
        for (pixel, channels) in self.second.chunks_exact_mut(16).enumerate() {
            let (y, x) = (pixel / 6 * 2, pixel % 6 * 2);
            for (channel, value) in channels.iter_mut().enumerate() {
                let weights = &net.conv.weights[channel * 144..][..144];
                let mut best = i32::MIN;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let mut sum = net.conv.bias[channel];
                        for ky in 0..3 {
                            let start = ((y + dy + ky) * 15 + x + dx) * 16;
                            sum += product(&self.first[start..][..48], &weights[ky * 48..][..48],
                                           net.conv.zero_in);
                        }
                        best = best.max(sum);
                    }
                }
                *value = net.conv.quantize(channel, best);
            }
        }
        let mut hidden = [0; 9];
        dense(&self.second, &mut hidden, &net.hidden);
        let mut logits = [0; 3];
        dense(&hidden, &mut logits, &net.logits);
        softmax(logits, net.softmax_weights)
    }
}

impl Layer {
    fn quantize(&self, channel: usize, sum: i32) -> i8 {
        let shift = self.shift[channel];
        let left = sum * (1 << shift.max(0));
        let scaled = ((i64::from(left) * i64::from(self.multiplier[channel]) + (1 << 30)) >> 31) as i32;
        let bits = (-shift).max(0);
        let mask = (1 << bits) - 1;
        let floor = scaled >> bits;
        let threshold = (mask >> 1) + i32::from(floor < 0);
        let rounded = floor + i32::from(scaled & mask > threshold);
        (rounded + self.zero_out).clamp(self.minimum, 127) as i8
    }
}

fn product(input: &[i8], weights: &[i8], zero: i32) -> i32 {
    input.iter().zip(weights).map(|(&x, &w)| (i32::from(x) - zero) * i32::from(w)).sum()
}

fn dense(input: &[i8], output: &mut [i8], layer: &Layer) {
    let width = input.len();
    for (channel, value) in output.iter_mut().enumerate() {
        let weights = &layer.weights[channel * width..][..width];
        *value = layer.quantize(channel, layer.bias[channel] + product(input, weights, layer.zero_in));
    }
}

fn softmax(logits: [i8; 3], exp: &[u32; 256]) -> [i8; 3] {
    let largest = i32::from(*logits.iter().max().unwrap());
    let weights = logits.map(|logit| u64::from(exp[(largest - i32::from(logit)) as usize]));
    let total: u64 = weights.iter().sum();
    weights.map(|w| (((w * 256 + total / 2) / total).min(255) as i32 - 128) as i8)
}
