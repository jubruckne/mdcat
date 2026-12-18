//! Additional GGML layouts used by m4. The group scales round to half precision.
use super::grids::*;
use half::f16;

fn parity(bits: u8) -> u8 {
    let seven = bits & 127;
    seven | ((seven.count_ones() as u8 & 1) << 7)
}

pub(in crate::gguf_view) fn decode(kind: u32, b: &[u8], i: usize) -> f32 {
    let word = |p: usize| u16::from_le_bytes([b[p], b[p + 1]]);
    let half = |p| f16::from_bits(word(p));
    let scaled = |base: f16, n: i16| (base * f16::from_f32(f32::from(n))).to_f32();
    let g = i / 32;
    let v = i / 8;
    let lane = i % 8;
    let nibble = |byte: u8| (byte >> (4 * (i / 16 % 2))) & 15;
    let two = |p: usize| (b[p + 32 * (i / 128) + i % 32] >> (2 * (g % 4))) & 3;
    match kind {
        10 => {
            // Q2_K
            let s = b[i / 16];
            scaled(half(80), i16::from(s & 15)) * f32::from(two(16))
                - scaled(half(82), i16::from(s >> 4))
        }
        11 => {
            // Q3_K
            let j = i / 16;
            let low = (b[96 + j % 8] >> (4 * (j / 8))) & 15;
            let high = (b[104 + j % 4] >> (2 * (j / 4))) & 3;
            let q = i16::from(two(32)) - if b[i % 32] & (1 << g) == 0 { 4 } else { 0 };
            scaled(half(108), i16::from(low | high << 4) - 32) * f32::from(q)
        }
        12 => {
            // Q4_K shares its scale packing with Q5_K.
            let (s, m) = super::super::q5_k_scale_offset(b, g);
            let q = (b[16 + g / 2 * 32 + i % 32] >> (4 * (g % 2))) & 15;
            scaled(half(0), i16::from(s)) * f32::from(q) - scaled(half(2), i16::from(m))
        }
        19 | 29 => {
            let (base, s, index, negative) = if kind == 19 {
                let w = word(34 + 2 * g);
                (
                    half(0),
                    (w >> 12) & 7,
                    u16::from(b[2 + v]) | (((w >> (3 * (v % 4))) & 7) << 8),
                    w & 0x8000 != 0,
                )
            } else {
                // IQ1_M stores one nibble of the f16 scale in each subscale word.
                let bits = (0..4).fold(0, |bits, k| bits | ((word(48 + 2 * k) >> 12) << (4 * k)));
                let s = (word(48 + 2 * (i / 64)) >> (3 * (i / 16 % 4))) & 7;
                let hi = b[32 + v / 2] >> (4 * (v % 2));
                (
                    f16::from_bits(bits),
                    s,
                    u16::from(b[v]) | u16::from(hi & 7) << 8,
                    hi & 8 != 0,
                )
            };
            let point = (IQ1S[usize::from(index)] >> (2 * lane)) & 3;
            let value = f32::from(point) - 1. + if negative { -0.125 } else { 0.125 };
            scaled(base, (2 * s + 1) as i16) * value
        }
        16..=18 | 22 => {
            let (s, signs, point) = match kind {
                16 | 18 => {
                    let p = if kind == 16 { 6 + 8 * g } else { 66 + 4 * g };
                    let w = u32::from_le_bytes(b[p..p + 4].try_into().unwrap());
                    let signs = parity((w >> (7 * (v % 4))) as u8);
                    let point = if kind == 16 {
                        IQ2XXS[usize::from(b[p - 4 + v % 4])]
                    } else {
                        IQ3XXS[usize::from(b[2 + i / 4])]
                    };
                    ((w >> 28) as u8, signs, point)
                }
                17 => {
                    let w = word(2 + 2 * v);
                    (
                        nibble(b[66 + g]),
                        parity((w >> 9) as u8),
                        IQ2XS[usize::from(w & 511)],
                    )
                }
                _ => {
                    let hi = (b[66 + g] >> (2 * (v % 4))) & 3;
                    (
                        nibble(b[74 + g]),
                        b[34 + v],
                        IQ2S[usize::from(b[2 + v]) + 256 * usize::from(hi)],
                    )
                }
            };
            let value = if kind == 18 {
                [1., 3., 5., 7., 9., 11., 13., 15.5][usize::from((point >> (3 * (i % 4))) & 7)]
            } else {
                [1., 3.125, 5.375][usize::from((point >> (2 * lane)) & 3)]
            };
            scaled(half(0), i16::from(2 * s + 1))
                * if signs & (1 << lane) != 0 {
                    -value
                } else {
                    value
                }
        }
        _ => unreachable!(),
    }
}
