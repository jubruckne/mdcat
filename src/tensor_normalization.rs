//! Maximum-absolute-value scaling factors for one GGUF tensor slice.
use anyhow::{bail, Result};
use mdcat::gguf_view::TensorData;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Normalization {
    #[default]
    Off,
    Row,
    Column,
    Table,
}
impl Normalization {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Row,
            Self::Row => Self::Column,
            Self::Column => Self::Table,
            Self::Table => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Row => "Row",
            Self::Column => "Column",
            Self::Table => "Table",
        }
    }
}

pub struct Scales {
    rows: Vec<f64>,
    columns: Vec<f64>,
    table: f64,
}
impl Scales {
    fn scan(
        data: &TensorData,
        plane: u64,
        rows: u64,
        columns: u64,
        cancel: &AtomicBool,
    ) -> Result<Option<Self>> {
        let mut row_scales = Vec::new();
        let mut column_scales = Vec::new();
        row_scales.try_reserve_exact(usize::try_from(rows)?)?;
        column_scales.try_reserve_exact(usize::try_from(columns)?)?;
        row_scales.resize(rows as usize, 0.0f64);
        column_scales.resize(columns as usize, 0.0f64);
        let mut index = plane * rows * columns;
        for row_scale in &mut row_scales {
            for column_scale in &mut column_scales {
                if index % 256 == 0 && cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let magnitude = data.number(index)?.abs();
                if magnitude.is_finite() {
                    *row_scale = row_scale.max(magnitude);
                    *column_scale = column_scale.max(magnitude);
                }
                index += 1;
            }
        }
        let table = row_scales.iter().copied().fold(0.0, f64::max);
        Ok(Some(Self {
            rows: row_scales,
            columns: column_scales,
            table,
        }))
    }

    pub fn apply(&self, mode: Normalization, index: u64, value: f64) -> f64 {
        let columns = self.columns.len() as u64;
        let scale = match mode {
            Normalization::Off => return value,
            Normalization::Row => self.rows[(index / columns % self.rows.len() as u64) as usize],
            Normalization::Column => self.columns[(index % columns) as usize],
            Normalization::Table => self.table,
        };
        if scale > 0.0 && value.is_finite() {
            value / scale
        } else {
            value
        }
    }
}

struct Job {
    plane: u64,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Result<Option<Scales>>>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct Normalizer {
    ready: Option<(u64, Arc<Scales>)>,
    job: Option<Job>,
}
impl Normalizer {
    pub fn scales(&self, plane: u64) -> Option<&Arc<Scales>> {
        self.ready
            .as_ref()
            .and_then(|(ready_plane, scales)| (*ready_plane == plane).then_some(scales))
    }

    pub fn pending(&self) -> bool {
        self.job.is_some()
    }

    pub fn cancel(&mut self) {
        self.job = None;
    }

    pub fn update(
        &mut self,
        data: &Arc<TensorData>,
        plane: u64,
        rows: u64,
        columns: u64,
    ) -> Result<bool> {
        if self.job.as_ref().is_some_and(|job| job.plane != plane) {
            self.cancel();
        }
        if self.scales(plane).is_some() {
            return Ok(false);
        }
        if let Some(job) = &self.job {
            let result = job.receiver.try_recv();
            if matches!(result, Err(mpsc::TryRecvError::Empty)) {
                return Ok(false);
            }
            self.job = None;
            let Some(scales) = result?? else {
                bail!("Normalization was cancelled");
            };
            self.ready = Some((plane, Arc::new(scales)));
            return Ok(true);
        }
        let data = Arc::clone(data);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("mdcat-tensor-normalization".into())
            .spawn(move || {
                let _ = sender.send(Scales::scan(&data, plane, rows, columns, &worker_cancel));
            })?;
        self.job = Some(Job {
            plane,
            cancel,
            receiver,
        });
        Ok(false)
    }
}
