//! Two-layer integer classifier and a 64-input refinement stage.

#[inline(never)]
pub fn classify(mut seed: u32) -> u32 {
    let features: [i32; 16] = core::array::from_fn(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed & 127) as i32 - 64
    });
    let hidden: [i32; 8] = core::array::from_fn(|index| {
        let h = index as i32;
        let mut sum = h * 3 - 7;
        for (index, feature) in features.iter().enumerate() {
            let i = index as i32;
            let weight = (h * 13 + i * 7 + h * i * 3) % 17 - 8;
            sum += feature * weight;
        }
        sum.max(0)
    });
    let mut score = 11;
    for (index, value) in hidden.iter().enumerate() {
        let h = index as i32;
        score += value * ((h * 9 + 2) % 13 - 6);
    }
    score.unsigned_abs() | (u32::from(score < 0) << 31)
}

pub fn refine(seed: u32) -> u32 {
    let mut digest = 0;
    for index in 1..=64u32 {
        let transformed = seed ^ index.wrapping_mul(0x9e37_79b9);
        digest = (digest ^ classify(transformed)).wrapping_mul(16_777_619);
    }
    digest
}
