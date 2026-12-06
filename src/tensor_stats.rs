//! Cancellable statistics over tensors and rows or columns of a slice.
use crate::tensor_normalization::{Normalization, Scales};
use anyhow::{Context, Result};
use mdcat::gguf_view::TensorData;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

pub const HOVER_DELAY: Duration = Duration::from_millis(250);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);
const QUANTIZED_BINS: usize = 16;
pub const HISTOGRAM_BINS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Tensor { planes: u64 },
    Table,
    Row(u64),
    Column(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub axis: Axis,
    pub plane: u64,
    pub quantized: bool,
    pub normalization: Normalization,
    // Logical value dimensions, excluding interleaved block metadata columns.
    pub rows: u64,
    pub columns: u64,
}
impl Target {
    pub fn count(self) -> u64 {
        match self.axis {
            Axis::Tensor { planes } => planes * self.rows * self.columns,
            Axis::Table => self.rows * self.columns,
            Axis::Row(_) => self.columns,
            Axis::Column(_) => self.rows,
        }
    }
    fn sample(
        self,
        data: &TensorData,
        scales: Option<&Scales>,
        index: u64,
    ) -> Result<(f64, Option<u32>)> {
        if let (true, Axis::Column(col)) = (self.quantized, self.axis) {
            let layout = data
                .quantization()
                .context("Tensor has no quantization blocks")?;
            let block_len = layout.block_len as u64;
            let fields = block_len + layout.metadata.len() as u64;
            let block =
                (self.plane * self.rows + index) * (self.columns / block_len) + col / fields;
            return Ok((data.quantized_number(block, (col % fields) as usize)?, None));
        }

        let flat = match self.axis {
            Axis::Tensor { .. } => index,
            Axis::Table => self.plane * self.rows * self.columns + index,
            Axis::Row(row) => (self.plane * self.rows + row) * self.columns + index,
            Axis::Column(col) => (self.plane * self.rows + index) * self.columns + col,
        };
        if !self.quantized {
            let (value, bits) = data.number_and_float_bits(flat)?;
            let value = scales.map_or(value, |scales| {
                scales.apply(self.normalization, flat, value)
            });
            return Ok((value, bits));
        }
        // Aggregate codes separately from scales and offsets.
        let layout = data
            .quantization()
            .context("Tensor has no quantization blocks")?;
        let block_len = layout.block_len as u64;
        let value = data.quantized_number(
            flat / block_len,
            layout.metadata.len() + (flat % block_len) as usize,
        )?;
        Ok((value, None))
    }
}

#[derive(Debug)]
pub struct FloatFieldHistograms {
    pub exponents: [u64; HISTOGRAM_BINS],
    pub mantissa: [u64; HISTOGRAM_BINS],
}
impl FloatFieldHistograms {
    fn new() -> Self {
        Self {
            exponents: [0; HISTOGRAM_BINS],
            mantissa: [0; HISTOGRAM_BINS],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CodeRange {
    pub minimum: u32,
    pub maximum: u32,
}
impl CodeRange {
    fn new() -> Self {
        Self {
            minimum: u32::MAX,
            maximum: 0,
        }
    }

    fn observe(&mut self, code: u32) {
        self.minimum = self.minimum.min(code);
        self.maximum = self.maximum.max(code);
    }

    fn bin(self, code: u32) -> usize {
        let range = u64::from(self.maximum - self.minimum).max(1);
        let offset = u64::from(code - self.minimum);
        ((offset * HISTOGRAM_BINS as u64 / range) as usize).min(HISTOGRAM_BINS - 1)
    }
}

#[derive(Debug)]
pub struct Distribution {
    pub count: u64,
    pub minimum: f64,
    pub maximum: f64,
    pub mean: f64,
    pub histogram: Vec<u64>,
}
impl Distribution {
    fn new(bins: usize) -> Self {
        Self {
            count: 0,
            minimum: f64::INFINITY,
            maximum: f64::NEG_INFINITY,
            mean: 0.0,
            histogram: vec![0; bins],
        }
    }

    fn observe(&mut self, value: f64) {
        self.count += 1;
        self.minimum = self.minimum.min(value);
        self.maximum = self.maximum.max(value);
        let weight = 1.0 / self.count as f64;
        self.mean = self.mean * (1.0 - weight) + value * weight;
    }

    fn bin(&mut self, value: f64) {
        let fraction = if self.minimum == self.maximum {
            0.0
        } else {
            let range = self.maximum - self.minimum;
            if range.is_finite() {
                (value - self.minimum) / range
            } else {
                (value * 0.5 - self.minimum * 0.5) / (self.maximum * 0.5 - self.minimum * 0.5)
            }
        };
        let bins = self.histogram.len();
        let bin = ((fraction * bins as f64) as usize).min(bins - 1);
        self.histogram[bin] += 1;
    }
}

#[derive(Debug)]
pub struct FloatSubset {
    pub values: Distribution,
    pub fields: FloatFieldHistograms,
}

#[derive(Debug)]
pub struct SignedFloatStatistics {
    pub negative: FloatSubset,
    pub positive: FloatSubset,
    pub all_fields: FloatFieldHistograms,
    pub exponent_range: CodeRange,
    pub mantissa_range: CodeRange,
    sign_mask: u32,
    mantissa_bits: usize,
    mantissa_mask: u32,
}
impl SignedFloatStatistics {
    fn new((exponent_bits, mantissa_bits): (usize, usize)) -> Self {
        let subset = || FloatSubset {
            values: Distribution::new(HISTOGRAM_BINS),
            fields: FloatFieldHistograms::new(),
        };
        Self {
            negative: subset(),
            positive: subset(),
            all_fields: FloatFieldHistograms::new(),
            exponent_range: CodeRange::new(),
            mantissa_range: CodeRange::new(),
            sign_mask: 1 << (exponent_bits + mantissa_bits),
            mantissa_bits,
            mantissa_mask: (1 << mantissa_bits) - 1,
        }
    }

    fn field_codes(&self, bits: u32) -> (u32, u32) {
        let exponent = (bits & (self.sign_mask - 1)) >> self.mantissa_bits;
        let mantissa = bits & self.mantissa_mask;
        (exponent, mantissa)
    }

    fn observe(&mut self, value: f64, bits: u32) {
        let (exponent, mantissa) = self.field_codes(bits);
        self.exponent_range.observe(exponent);
        self.mantissa_range.observe(mantissa);
        self.subset_mut(bits).values.observe(value);
    }

    fn bin(&mut self, value: f64, bits: u32) {
        let (exponent, mantissa) = self.field_codes(bits);
        let exponent_bin = self.exponent_range.bin(exponent);
        let mantissa_bin = self.mantissa_range.bin(mantissa);
        let subset = self.subset_mut(bits);
        subset.values.bin(value);
        subset.fields.exponents[exponent_bin] += 1;
        subset.fields.mantissa[mantissa_bin] += 1;
    }

    fn subset_mut(&mut self, bits: u32) -> &mut FloatSubset {
        if bits & self.sign_mask != 0 {
            &mut self.negative
        } else {
            &mut self.positive
        }
    }

    fn combine_fields(&mut self) {
        let sum = |into: &mut [u64], negative: &[u64], positive: &[u64]| {
            for ((count, negative), positive) in into.iter_mut().zip(negative).zip(positive) {
                *count = negative + positive;
            }
        };
        sum(
            &mut self.all_fields.exponents,
            &self.negative.fields.exponents,
            &self.positive.fields.exponents,
        );
        sum(
            &mut self.all_fields.mantissa,
            &self.negative.fields.mantissa,
            &self.positive.fields.mantissa,
        );
    }
}

#[derive(Debug)]
pub struct Statistics {
    pub total: u64,
    pub values: Distribution,
    pub signed: Option<SignedFloatStatistics>,
    pub metadata: Vec<(&'static str, Statistics)>,
}
impl Statistics {
    #[cfg(test)]
    pub(crate) fn calculate(
        target: Target,
        data: &TensorData,
        cancel: &AtomicBool,
    ) -> Result<Option<Self>> {
        Self::scan(target, data, None, cancel, &AtomicU64::new(0))
    }

    fn scan(
        target: Target,
        data: &TensorData,
        scales: Option<&Scales>,
        cancel: &AtomicBool,
        progress: &AtomicU64,
    ) -> Result<Option<Self>> {
        let signed = data.float_field_widths().map(SignedFloatStatistics::new);
        let bins = if target.quantized {
            QUANTIZED_BINS
        } else {
            HISTOGRAM_BINS
        };
        let Some(mut result) =
            Self::collect(target.count(), bins, cancel, Some(progress), signed, |i| {
                target.sample(data, scales, i)
            })?
        else {
            return Ok(None);
        };
        if target.quantized {
            if !matches!(target.axis, Axis::Column(_)) {
                let layout = data
                    .quantization()
                    .context("Tensor has no quantization blocks")?;
                let blocks_per_row = target.columns / layout.block_len as u64;
                let (first, count) = match target.axis {
                    Axis::Row(row) => (
                        (target.plane * target.rows + row) * blocks_per_row,
                        blocks_per_row,
                    ),
                    Axis::Tensor { .. } => (0, target.count() / layout.block_len as u64),
                    Axis::Table => (
                        target.plane * target.rows * blocks_per_row,
                        target.rows * blocks_per_row,
                    ),
                    Axis::Column(_) => unreachable!(),
                };
                for (field, label) in layout.metadata.iter().enumerate() {
                    let label = match *label {
                        "Scale" => "Scales",
                        "Min" => "Offsets",
                        _ => continue,
                    };
                    let Some(stats) =
                        Self::collect(count, QUANTIZED_BINS, cancel, None, None, |i| {
                            Ok((data.quantized_number(first + i, field)?, None))
                        })?
                    else {
                        return Ok(None);
                    };
                    result.metadata.push((label, stats));
                }
                for (prefix, label) in [("Subscale", "Subscales"), ("Suboffset", "Suboffsets")] {
                    let fields: Vec<_> = layout
                        .metadata
                        .iter()
                        .enumerate()
                        .filter_map(|(i, field)| field.starts_with(prefix).then_some(i))
                        .collect();
                    if fields.is_empty() {
                        continue;
                    }
                    let n = fields.len() as u64;
                    let Some(stats) =
                        Self::collect(count * n, QUANTIZED_BINS, cancel, None, None, |i| {
                            let value =
                                data.quantized_number(first + i / n, fields[(i % n) as usize])?;
                            Ok((value, None))
                        })?
                    else {
                        return Ok(None);
                    };
                    result.metadata.push((label, stats));
                }
            }
        }
        Ok(Some(result))
    }
    fn collect(
        total: u64,
        bins: usize,
        cancel: &AtomicBool,
        progress: Option<&AtomicU64>,
        signed: Option<SignedFloatStatistics>,
        sample: impl Fn(u64) -> Result<(f64, Option<u32>)>,
    ) -> Result<Option<Self>> {
        let mut result = Self {
            total,
            values: Distribution::new(bins),
            signed,
            metadata: Vec::new(),
        };
        for i in 0..result.total {
            if i % 256 == 0 {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                if let Some(progress) = progress {
                    progress.store(i, Ordering::Relaxed);
                }
            }
            let (value, bits) = sample(i)?;
            if !value.is_finite() {
                continue;
            }
            result.values.observe(value);
            if let (Some(signed), Some(bits)) = (&mut result.signed, bits) {
                signed.observe(value, bits);
            }
        }
        for i in 0..result.total {
            if i % 256 == 0 {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                if let Some(progress) = progress {
                    progress.store(total.saturating_add(i), Ordering::Relaxed);
                }
            }
            let (value, bits) = sample(i)?;
            if !value.is_finite() {
                continue;
            }
            result.values.bin(value);
            if let (Some(signed), Some(bits)) = (&mut result.signed, bits) {
                signed.bin(value, bits);
            }
        }
        if let Some(signed) = &mut result.signed {
            signed.combine_fields();
        }
        if let Some(progress) = progress {
            progress.store(total.saturating_mul(2), Ordering::Relaxed);
        }
        Ok(Some(result))
    }
}

type Outcome = std::result::Result<Arc<Statistics>, String>;
#[derive(Default)]
pub struct Hover {
    target: Option<Target>,
    started: Option<Instant>,
    result: Option<Outcome>,
    receiver: Option<mpsc::Receiver<Outcome>>,
    cancel: Option<Arc<AtomicBool>>,
    progress: Option<Arc<AtomicU64>>,
    progress_updated: Option<Instant>,
    displayed_progress: u64,
    cache: VecDeque<(Target, Arc<Statistics>)>,
}
impl Drop for Hover {
    fn drop(&mut self) {
        self.cancel_job();
    }
}
impl Hover {
    fn cancel_job(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.receiver = None;
        self.progress = None;
        self.progress_updated = None;
        self.displayed_progress = 0;
    }
    pub fn update(
        &mut self,
        target: Option<Target>,
        data: &Arc<TensorData>,
        scales: Option<&Arc<Scales>>,
        now: Instant,
    ) {
        if target != self.target {
            self.cancel_job();
            self.target = target;
            self.started = Some(now);
            self.result = None;
            if let Some(target) = target {
                if let Some(index) = self.cache.iter().position(|(key, _)| *key == target) {
                    let entry = self.cache.remove(index).unwrap();
                    self.result = Some(Ok(Arc::clone(&entry.1)));
                    self.cache.push_back(entry);
                }
            }
        }
        let Some(target) = self.target else {
            return;
        };
        if let Some(progress) = &self.progress {
            if self
                .progress_updated
                .is_none_or(|last| now.duration_since(last) >= PROGRESS_INTERVAL)
            {
                self.progress_updated = Some(now);
                self.displayed_progress = progress.load(Ordering::Relaxed);
            }
        }
        if let Some(receiver) = &self.receiver {
            match receiver.try_recv() {
                Ok(result) => {
                    if let Ok(stats) = &result {
                        self.cache.push_back((target, Arc::clone(stats)));
                        if self.cache.len() > 16 {
                            self.cache.pop_front();
                        }
                    }
                    self.result = Some(result);
                    self.receiver = None;
                    self.cancel = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.result = Some(Err("Statistics worker stopped".into()));
                    self.receiver = None;
                    self.cancel = None;
                }
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if self.result.is_none() && self.receiver.is_none() && self.visible(now) {
            let (sender, receiver) = mpsc::channel();
            let data = Arc::clone(data);
            let scales = scales.cloned();
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            let progress = Arc::new(AtomicU64::new(0));
            let worker_progress = Arc::clone(&progress);
            match std::thread::Builder::new()
                .name("mdcat-tensor-stats".into())
                .spawn(move || {
                    let result = match Statistics::scan(
                        target,
                        &data,
                        scales.as_deref(),
                        &worker_cancel,
                        &worker_progress,
                    ) {
                        Ok(Some(stats)) => Ok(Arc::new(stats)),
                        Ok(None) => return,
                        Err(error) => Err(format!("{error:#}")),
                    };
                    let _ = sender.send(result);
                }) {
                Ok(_) => {
                    self.receiver = Some(receiver);
                    self.cancel = Some(cancel);
                    self.progress = Some(progress);
                    self.progress_updated = Some(now);
                }
                Err(error) => {
                    self.result = Some(Err(format!("Could not start statistics worker: {error}")))
                }
            }
        }
    }
    pub fn target(&self) -> Option<Target> {
        self.target
    }
    pub fn visible(&self, now: Instant) -> bool {
        self.target.is_some()
            && self
                .started
                .is_some_and(|start| now.saturating_duration_since(start) >= HOVER_DELAY)
    }
    pub fn needs_tick(&self) -> bool {
        self.target.is_some() && (!self.visible(Instant::now()) || self.result.is_none())
    }
    pub fn progress_percent(&self) -> u64 {
        self.target.map_or(0, |target| {
            (100 * u128::from(self.displayed_progress) / (2 * u128::from(target.count()))) as u64
        })
    }
    pub fn result(&self) -> Option<&Outcome> {
        self.result.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn complete_row_and_column_statistics_include_offscreen_values() {
        let (_dir, path) = crate::tensor_view::tests::fixture();
        let data = TensorData::open(&path, 0).unwrap();
        let row = Target {
            axis: Axis::Row(1),
            plane: 1,
            quantized: false,
            normalization: Normalization::Off,
            rows: 3,
            columns: 4,
        };
        let stats = Statistics::calculate(row, &data, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let values = &stats.values;
        assert_eq!(
            (stats.total, values.count, values.minimum, values.maximum),
            (4, 4, 16.0, 19.0)
        );
        assert!((values.mean - 17.5).abs() < 1e-12);
        assert_eq!(values.histogram.iter().sum::<u64>(), 4);
        let column = Target {
            axis: Axis::Column(2),
            ..row
        };
        let stats = Statistics::calculate(column, &data, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let values = &stats.values;
        assert_eq!(
            (stats.total, values.minimum, values.maximum),
            (3, 14.0, 22.0)
        );
        assert!((values.mean - 18.0).abs() < 1e-12);
        assert!(Statistics::calculate(column, &data, &AtomicBool::new(true))
            .unwrap()
            .is_none());
    }

    #[test]
    fn scalar_float_histograms_share_storage_code_ranges_across_sign_groups() {
        for (kind, exponent_bits, mantissa_bits, scalar_bytes) in
            [(0, 8, 23, 4), (1, 5, 10, 2), (30, 8, 7, 2)]
        {
            let exponent_mask = (1u32 << exponent_bits) - 1;
            let mantissa_mask = (1u32 << mantissa_bits) - 1;
            let sign = 1u32 << (exponent_bits + mantissa_bits);
            let subnormal = 1 << (mantissa_bits - 1);
            let largest_negative = sign | ((exponent_mask - 1) << mantissa_bits) | mantissa_mask;
            let one = (exponent_mask >> 1) << mantissa_bits;
            let nan = (exponent_mask << mantissa_bits) | 1;
            let payload = [
                subnormal,
                largest_negative,
                one,
                nan,
                sign,
                0,
                sign | one,
                sign | nan,
            ]
            .into_iter()
            .cycle()
            .take(24)
            .flat_map(|bits| bits.to_le_bytes().into_iter().take(scalar_bytes));
            let (_dir, path) = crate::tensor_view::tests::scalar_fixture(kind, payload);
            let data = TensorData::open(&path, 0).unwrap();
            let row = Target {
                axis: Axis::Row(0),
                plane: 0,
                quantized: false,
                normalization: Normalization::Off,
                rows: 3,
                columns: 4,
            };
            let stats = Statistics::calculate(row, &data, &AtomicBool::new(false))
                .unwrap()
                .unwrap();
            let signed = stats.signed.unwrap();
            assert_eq!(stats.values.count, 3);
            assert_eq!(stats.values.histogram.len(), HISTOGRAM_BINS);
            assert_eq!(signed.exponent_range.minimum, 0);
            assert_eq!(signed.exponent_range.maximum, exponent_mask - 1);
            assert_eq!(signed.mantissa_range.minimum, 0);
            assert_eq!(signed.mantissa_range.maximum, mantissa_mask);
            assert_eq!(signed.negative.values.count, 1);
            assert_eq!(signed.positive.values.count, 2);
            let mut negative_bins = [0; HISTOGRAM_BINS];
            negative_bins[HISTOGRAM_BINS - 1] = 1;
            let mut positive_bins = [0; HISTOGRAM_BINS];
            positive_bins[0] = 1;
            positive_bins[HISTOGRAM_BINS / 2] = 1;
            let mut all_bins = positive_bins;
            all_bins[HISTOGRAM_BINS - 1] = 1;
            for (fields, bins) in [
                (&signed.negative.fields, negative_bins),
                (&signed.positive.fields, positive_bins),
                (&signed.all_fields, all_bins),
            ] {
                assert_eq!(fields.exponents, bins);
                assert_eq!(fields.mantissa, bins);
            }

            let zeros = Target {
                axis: Axis::Row(1),
                ..row
            };
            let stats = Statistics::calculate(zeros, &data, &AtomicBool::new(false))
                .unwrap()
                .unwrap();
            let signed = stats.signed.unwrap();
            let negative = signed.negative.values;
            let positive = signed.positive.values;
            assert_eq!(
                (
                    stats.total,
                    stats.values.count,
                    negative.count,
                    positive.count
                ),
                (4, 3, 2, 1)
            );
            assert_eq!(
                (negative.minimum, negative.maximum, negative.mean),
                (-1.0, 0.0, -0.5)
            );
            assert!(negative.maximum.is_sign_negative());
            assert_eq!(positive.minimum.to_bits(), 0);
            assert_eq!(negative.histogram[0], 1);
            assert_eq!(negative.histogram[HISTOGRAM_BINS - 1], 1);
            assert_eq!(positive.histogram[0], 1);
            assert_eq!(negative.histogram.iter().sum::<u64>(), 2);
            assert_eq!(positive.histogram.iter().sum::<u64>(), 1);
            assert_eq!(signed.all_fields.mantissa[0], 3);
            assert_eq!(signed.all_fields.mantissa.iter().sum::<u64>(), 3);
        }
    }

    #[test]
    fn quantized_row_statistics_exclude_scales_and_scale_columns_remain_separate() {
        let (_dir, path) = crate::tensor_view::tests::quantized_fixture(false);
        let data = TensorData::open(&path, 0).unwrap();
        let row = Target {
            axis: Axis::Row(0),
            plane: 0,
            quantized: true,
            normalization: Normalization::Off,
            rows: 2,
            columns: 64,
        };
        let stats = Statistics::calculate(row, &data, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let values = &stats.values;
        assert_eq!(
            (stats.total, values.minimum, values.maximum),
            (64, -16.0, 15.0)
        );
        assert!((values.mean + 0.5).abs() < 1e-12);
        let scales = Statistics::calculate(
            Target {
                axis: Axis::Column(0),
                ..row
            },
            &data,
            &AtomicBool::new(false),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (
                scales.total,
                scales.values.minimum,
                scales.values.maximum,
                scales.values.mean
            ),
            (2, 15360.0, 16896.0, 16128.0)
        );
        let codes = Statistics::calculate(
            Target {
                axis: Axis::Column(1),
                ..row
            },
            &data,
            &AtomicBool::new(false),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (
                codes.values.minimum,
                codes.values.maximum,
                codes.values.mean
            ),
            (-16.0, -16.0, -16.0)
        );
    }

    #[test]
    fn non_finite_values_are_counted_but_excluded_from_aggregates() {
        let (_dir, path) = crate::tensor_view::tests::fixture();
        let mut bytes = std::fs::read(&path).unwrap();
        let payload = bytes.len() - 24 * 4;
        bytes[payload..payload + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        let data = TensorData::open(&path, 0).unwrap();
        let target = Target {
            axis: Axis::Row(0),
            plane: 0,
            quantized: false,
            normalization: Normalization::Off,
            rows: 3,
            columns: 4,
        };
        let stats = Statistics::calculate(target, &data, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let values = &stats.values;
        assert_eq!(
            (
                stats.total,
                values.count,
                values.minimum,
                values.maximum,
                values.mean
            ),
            (4, 3, 1.0, 3.0, 2.0)
        );
        assert_eq!(values.histogram.iter().sum::<u64>(), 3);
    }
}
