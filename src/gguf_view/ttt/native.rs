//! Additional storage formats from m4's float8.h, datatype.cpp and qx3_1.h.
use super::super::TensorValue;
use half::f16;

#[derive(Clone, Copy)]
pub(in crate::gguf_view) enum Native {
    Unsigned(usize),
    Float8(u8),
    HiFloat,
    Posit(u8),
    Qx20,
    Qx21,
    Qx30,
    Qx31,
    Qx31_128,
    Qx30_128,
}
impl Native {
    pub(super) fn layout(self) -> (u64, u64) {
        match self {
            Self::Unsigned(n) => (1, n as u64),
            Self::Float8(_) | Self::HiFloat | Self::Posit(_) => (1, 1),
            Self::Qx20 => (64, 18),
            Self::Qx21 => (64, 22),
            Self::Qx30 => (32, 13),
            Self::Qx31 => (256, 106),
            Self::Qx31_128 => (128, 56),
            Self::Qx30_128 => (128, 52),
        }
    }
    pub(in crate::gguf_view) fn decode(self, data: &[u8], index: usize) -> TensorValue {
        let (block, size) = self.layout();
        let start = index / block as usize * size as usize;
        let b = &data[start..start + size as usize];
        let i = index % block as usize;
        TensorValue::Float(match self {
            Self::Unsigned(n) => {
                let mut bytes = [0; 8];
                bytes[..n].copy_from_slice(b);
                return TensorValue::Unsigned(u64::from_le_bytes(bytes));
            }
            Self::Float8(m) => float8(b[0], m),
            Self::HiFloat => hifloat(b[0]),
            Self::Posit(es) => posit(b[0], es),
            Self::Qx20 | Self::Qx21 => qx2(b, i),
            Self::Qx30 => {
                let low = (b[1 + i % 8] >> (2 * (i / 8))) & 3;
                let high = (b[9 + i / 8] >> (i % 8)) & 1;
                qx30(b[0], usize::from(low | high << 2))
            }
            Self::Qx30_128 => qx30(b[i / 32], code(&b[4..], i)),
            Self::Qx31 => qx31(f16::from_le_bytes([b[0], b[1]]), &b[2..10], &b[10..], i),
            Self::Qx31_128 => {
                let j = 2 * (i / 64);
                let word = u16::from_le_bytes([b[j], b[j + 1]]);
                let mut scale = f16::from_bits((word & 4095) << 2);
                if word & (1 << (12 + i / 16 % 4)) != 0 {
                    scale *= f16::from_f32(1.08);
                }
                qx31(scale, &b[4..8], &b[8..], i)
            }
        })
    }
}

fn float8(bits: u8, m: u8) -> f32 {
    let a = bits & 127;
    let e = a >> m;
    let fraction = a & ((1 << m) - 1);
    let bias = (1 << (6 - m)) - 1;
    let value = if m == 3 && a == 127 {
        f32::NAN
    } else if m != 3 && e == 127 >> m {
        if fraction == 0 {
            f32::INFINITY
        } else {
            f32::NAN
        }
    } else {
        let significand = if e == 0 {
            fraction
        } else {
            fraction | (1 << m)
        };
        f32::from(significand) * 2f32.powi(i32::from(e.max(1)) - bias - i32::from(m))
    };
    if bits >= 128 {
        -value
    } else {
        value
    }
}

fn hifloat(bits: u8) -> f32 {
    let a = bits & 127;
    let value = match a {
        0 => return if bits == 0 { 0. } else { f32::NAN },
        111 => f32::INFINITY,
        1..=7 => 2f32.powi(i32::from(a) - 23),
        _ => {
            let w = [0, 0, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4][usize::from(a >> 3)];
            let m = 3.min(5 - w);
            let e = if w == 0 {
                0
            } else {
                let lead = 1u8 << (w - 1);
                let field = a >> m;
                let n = i32::from(lead | (field & (lead - 1)));
                if field & lead == 0 {
                    n
                } else {
                    -n
                }
            };
            (1. + f32::from(a & ((1 << m) - 1)) / f32::from(1u8 << m)) * 2f32.powi(e)
        }
    };
    if bits >= 128 {
        -value
    } else {
        value
    }
}
fn posit(bits: u8, es: u8) -> f32 {
    if bits == 0 {
        return 0.;
    }
    if bits == 128 {
        return f32::NAN;
    }
    let a = (bits as i8).unsigned_abs();
    let ones = a & 64 != 0;
    let run = if ones {
        (a << 1).leading_ones()
    } else {
        (a << 1).leading_zeros()
    } as i32;
    let regime = if ones { run - 1 } else { -run };
    let remaining = (6 - run).max(0);
    let exponent = (i32::from(a) << es >> remaining) & ((1 << es) - 1);
    let m = (remaining - i32::from(es)).max(0);
    let value = (1. + f32::from(a & ((1 << m) - 1)) / f32::from(1u8 << m))
        * 2f32.powi((regime << es) + exponent);
    if bits >= 128 {
        -value
    } else {
        value
    }
}

// Each of three packed groups lends bit g of each nibble to group 3.
fn code(q: &[u8], i: usize) -> usize {
    let g = i / 32 % 4;
    let nibble = |k: usize| usize::from(q[i / 128 * 48 + k * 16 + i % 16] >> (i / 16 % 2 * 4) & 15);
    if g == 3 {
        (nibble(0) & 1) | (nibble(1) & 2) | (nibble(2) & 4)
    } else {
        let mask = (1 << g) - 1;
        (nibble(g) & mask) | ((nibble(g) >> 1) & !mask)
    }
}
fn qx30(scale: u8, code: usize) -> f32 {
    if scale & 127 == 127 {
        return 0.;
    }
    float8(scale, 3) / 1024. * [-64., -40., -24., -11., 0., 13., 28., 49.][code]
}
fn qx31(scale: f16, grids: &[u8], q: &[u8], i: usize) -> f32 {
    const LEVELS: [[i16; 8]; 8] = [
        [-197, -122, -67, -27, 0, 33, 79, 145],
        [-240, -152, -88, -37, 0, 41, 95, 171],
        [-269, -170, -96, -39, 0, 52, 123, 217],
        [-308, -189, -105, -42, 0, 64, 145, 272],
        [-334, -211, -125, -56, 0, 45, 109, 196],
        [-398, -232, -128, -53, 0, 60, 138, 247],
        [-457, -298, -164, -70, 0, 76, 180, 359],
        [-567, -301, -194, -111, -47, 0, 86, 225],
    ];
    let grid = (grids[i / 32] >> (i / 16 % 2 * 4)) & 15;
    let value = scale.to_f32() * f32::from(LEVELS[usize::from(grid & 7)][code(q, i)]);
    if grid >= 8 {
        -value
    } else {
        value
    }
}
const QX2_0: [i8; 64] = [
    0, -28, 44, -71, 0, -44, 23, 85, 0, -23, 24, -52, 0, -25, 51, -91, -23, 0, -57, 44, -31, 0, 65,
    22, -27, 0, -50, 24, -21, 0, -62, 37, 27, -127, 0, -36, 27, 62, 0, -22, 43, -79, 0, -19, 24,
    126, 0, -42, 62, 25, -22, 0, -64, 24, -32, 0, 84, 26, -24, 0, -53, 43, -22, 0,
];
const QX2_1: [i8; 64] = [
    0, -30, 39, -67, 0, -44, 20, 93, 0, -18, 21, -50, 0, -21, 50, -84, -36, 0, -60, 46, -19, 0, 66,
    19, -17, 0, -47, 32, -29, 0, -74, 21, 21, -127, 0, -32, 42, 66, 0, -19, 43, -96, 0, -21, 22,
    127, 0, -41, 62, 18, -17, 0, -62, 33, -36, 0, 81, 23, -27, 0, -52, 40, -18, 0,
];
// The last pair occupies the low bits. Each weight selects a six-bit
// window including the state left by the preceding symbols.
fn qx2(b: &[u8], i: usize) -> f32 {
    let pair_bits = (b.len() - 2) / 4;
    let header = u16::from_le_bytes([b[b.len() - 2], b[b.len() - 1]]);
    let bit = (31 - i / 2) * pair_bits + if i.is_multiple_of(2) { 2 } else { 0 };
    let word = u16::from_le_bytes([b[bit / 8], b[bit / 8 + 1]]);
    let mut code = (word >> (bit % 8)) & 63;
    let (levels, scale) = if pair_bits == 4 {
        // The first two weights after each boundary still contain state
        // bits affected by the header's XOR update.
        if i % 16 < 2 {
            let mask = match i / 16 {
                1 => 15 * ((header >> 4) & 1),
                2 => [0, 5, 6, 9][usize::from((header >> 5) & 3)],
                3 => 15 * ((header >> 7) & 1),
                _ => 0,
            };
            code ^= (mask << (2 + 2 * (i % 2))) & 63;
        }
        let scale = match header >> 8 {
            n @ 0..=15 => [
                0, 6, 8, 11, 16, 23, 32, 45, 64, 91, 128, 181, 256, 362, 512, 724,
            ][usize::from(n)],
            n => (n - 8) << 7,
        };
        (&QX2_0, scale)
    } else {
        (&QX2_1, (header >> 1) & 0x7ffc)
    };
    f32::from(levels[usize::from(code)]) * half::f16::from_bits(scale).to_f32()
}
