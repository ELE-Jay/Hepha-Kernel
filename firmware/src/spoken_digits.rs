//! Two int8 exits for recorded spoken-zero and spoken-one spectrograms.

pub const FEATURES: usize = 64;
const HIDDEN: usize = 24;
const FIRST: usize = 1 + HIDDEN * (FEATURES + 4);
const SECOND: usize = 1 + HIDDEN * (HIDDEN + 4);
const HEAD: usize = 1 + 2 * (HIDDEN + 4);
pub const PARAMETER_BYTES: usize = FIRST + SECOND + 2 * HEAD;

#[derive(Clone, Copy)]
pub struct Prediction {
    pub label: u32,
    pub margin: u32,
    pub digest: u32,
}

pub struct Workspace {
    first: [i8; HIDDEN],
    second: [i8; HIDDEN],
}

impl Workspace {
    pub const fn new() -> Self {
        Self { first: [0; HIDDEN], second: [0; HIDDEN] }
    }

    pub fn early(&mut self, input: &[u8; FEATURES], parameters: &[u8; PARAMETER_BYTES]) -> Prediction {
        let input = input.map(|x| x as i8);
        activated(&input, &mut self.first, &parameters[..FIRST]);
        classify(&self.first, &parameters[FIRST+SECOND..][..HEAD])
    }

    pub fn refine(&mut self, parameters: &[u8; PARAMETER_BYTES]) -> Prediction {
        activated(&self.first, &mut self.second, &parameters[FIRST..][..SECOND]);
        classify(&self.second, &parameters[FIRST+SECOND+HEAD..])
    }
}

fn dot(input: &[i8], layer: &[u8], class: usize, outputs: usize) -> i32 {
    let width = input.len();
    let weights = &layer[1+class*width..][..width];
    let bias = 1 + outputs*width + class*4;
    i32::from_le_bytes(layer[bias..][..4].try_into().unwrap())
        + input.iter().zip(weights).map(|(&x, &w)| i32::from(x)*i32::from(w as i8)).sum::<i32>()
}

fn activated(input: &[i8], out: &mut [i8], layer: &[u8]) {
    let outputs = out.len();
    for (class, value) in out.iter_mut().enumerate() {
        *value = (dot(input, layer, class, outputs) >> layer[0]).clamp(0, 127) as i8;
    }
}

fn classify(input: &[i8], head: &[u8]) -> Prediction {
    let [a, b] = [dot(input, head, 0, 2), dot(input, head, 1, 2)];
    let digest = [a, b].into_iter().flat_map(i32::to_le_bytes)
        .fold(2166136261u32, |h, byte| (h ^ u32::from(byte)).wrapping_mul(16777619));
    Prediction { label: u32::from(b > a), margin: a.abs_diff(b), digest }
}
