use crate::annotation::Annotation;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
pub(crate) use winnerboard_input::Sample;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_POINTS: usize = 200_000;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stroke {
    pub eraser: bool,
    pub points: Vec<Sample>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Note {
    version: u32,
    strokes: Vec<Stroke>,
}

pub struct Document {
    pub annotation: Option<Annotation>,
    viewport: [i32; 2],
    pub pen_only: bool,
    pub eraser: bool,
    pub scale: f64,
    pub offset: [f64; 2],
    note: Note,
    pub base: Option<crate::paint::Canvas>,
    active: Option<Stroke>,
    undone: Vec<Stroke>,
    point_count: usize,
    directory: PathBuf,
    saved: Option<Vec<u8>>,
    dirty: bool,
}

fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(meta) if !meta.is_file() || meta.len() > MAX_BYTES as u64 => {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(_) => {}
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}

impl Document {
    pub fn load(pen_only: bool, annotation: Option<Annotation>) -> io::Result<Self> {
        let mut document = Self {
            annotation,
            viewport: [0; 2],
            pen_only,
            eraser: false,
            scale: 1.0,
            offset: [0.0; 2],
            note: Note {
                version: 1,
                strokes: Vec::new(),
            },
            base: None,
            active: None,
            undone: Vec::new(),
            point_count: 0,
            directory: PathBuf::new(),
            saved: None,
            dirty: false,
        };
        if document.annotation.is_some() {
            return Ok(document);
        }
        let directory = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|home| home.join(".local/share"))
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no data directory"))?
            .join("winnerboard");
        document.directory = directory;
        document.saved = read(&document.directory.join("ink.json"))?;
        let Some(bytes) = &document.saved else {
            return Ok(document);
        };
        let note: Note = serde_json::from_slice(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let point_count = note
            .strokes
            .iter()
            .map(|stroke| stroke.points.len())
            .sum::<usize>();
        if note.version != 1
            || point_count > MAX_POINTS
            || note.strokes.iter().any(|stroke| stroke.points.is_empty())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        document.point_count = point_count;
        document.note = note;
        Ok(document)
    }

    pub fn resize(&mut self, viewport: [i32; 2]) {
        if self.viewport != viewport {
            self.base = None;
            self.viewport = viewport;
            if self.annotation.is_some() {
                self.fit();
            }
        }
    }

    fn fit(&mut self) {
        self.base = None;
        if let Some(image) = &self.annotation {
            let [_, _, w, h] = image.crop.map(f64::from);
            let [vw, vh] = self.viewport.map(f64::from);
            self.scale = (vw / w).min((vh - 48.).max(1.) / h);
            self.offset = [(vw - w * self.scale) / 2., (vh + 48. - h * self.scale) / 2.];
        } else {
            self.scale = 1.;
            self.offset = [0.; 2];
        }
    }

    pub fn selecting(&self) -> bool {
        self.annotation.as_ref().is_some_and(|a| a.selecting)
    }

    pub fn selection(&self) -> Option<[i32; 4]> {
        let a = self.annotation.as_ref().filter(|a| a.selecting)?;
        let points = &self.active.as_ref()?.points;
        let start = points.first()?;
        let end = points.last()?;
        let [_, _, w, h] = a.crop;
        let x = start.x.min(end.x).clamp(0., w.into());
        let y = start.y.min(end.y).clamp(0., h.into());
        let right = start.x.max(end.x).clamp(0., w.into());
        let bottom = start.y.max(end.y).clamp(0., h.into());
        (right > x && bottom > y).then_some([
            x as i32,
            y as i32,
            right.ceil() as i32 - x as i32,
            bottom.ceil() as i32 - y as i32,
        ])
    }

    pub fn completed(&self) -> &[Stroke] {
        &self.note.strokes
    }

    pub fn active(&self) -> Option<&Stroke> {
        self.active.as_ref()
    }

    pub fn begin(&mut self, sample: Sample, eraser: bool) {
        if let Some(a) = &mut self.annotation {
            a.status = "Save";
        }
        self.finish();
        if self.point_count < MAX_POINTS {
            self.active = Some(Stroke {
                eraser,
                points: Vec::new(),
            });
            self.extend(sample);
            if self
                .active
                .as_ref()
                .is_some_and(|stroke| stroke.points.is_empty())
            {
                self.cancel();
            }
        }
    }

    pub fn extend(&mut self, mut sample: Sample) {
        let Some(stroke) = &mut self.active else {
            return;
        };
        if self.point_count + stroke.points.len() >= MAX_POINTS {
            return;
        }
        sample.x = (sample.x - self.offset[0]) / self.scale;
        sample.y = (sample.y - self.offset[1]) / self.scale;
        if sample.x.is_finite()
            && sample.y.is_finite()
            && [sample.pressure, sample.rotation, sample.distance]
                .into_iter()
                .flatten()
                .all(f64::is_finite)
            && sample
                .tilt
                .is_none_or(|axes| axes.into_iter().all(f64::is_finite))
        {
            stroke.points.push(sample);
        }
    }

    pub fn finish(&mut self) {
        if self.selecting() {
            if let Some(crop) = self.selection()
                && let Some(a) = &mut self.annotation
            {
                a.crop = crop;
                a.selecting = false;
                self.fit();
            }
            self.cancel();
            return;
        }
        if let Some(stroke) = self.active.take() {
            self.point_count += stroke.points.len();
            self.note.strokes.push(stroke);
            self.undone.clear();
            self.dirty = true;
        }
    }

    pub fn cancel(&mut self) {
        if self.active.take().is_some() {
            self.base = None;
        }
    }

    pub fn undo(&mut self) {
        if self.selecting() {
            return;
        }
        if let Some(a) = &mut self.annotation {
            a.status = "Save";
        }
        self.finish();
        if let Some(stroke) = self.note.strokes.pop() {
            self.base = None;
            self.point_count -= stroke.points.len();
            self.undone.push(stroke);
            self.dirty = true;
        }
    }

    pub fn redo(&mut self) {
        if self.selecting() {
            return;
        }
        if let Some(a) = &mut self.annotation {
            a.status = "Save";
        }
        self.finish();
        if let Some(stroke) = self.undone.pop() {
            self.point_count += stroke.points.len();
            self.note.strokes.push(stroke);
            self.dirty = true;
        }
    }

    pub fn transform(&mut self, from: [f64; 2], to: [f64; 2], ratio: f64) {
        if !ratio.is_finite() || ratio <= 0.0 {
            return;
        }
        let scale = (self.scale * ratio).clamp(0.1, 16.0);
        let offset: [f64; 2] =
            std::array::from_fn(|i| to[i] - (from[i] - self.offset[i]) * (scale / self.scale));
        if offset.into_iter().all(f64::is_finite) {
            self.base = None;
            self.offset = offset;
            self.scale = scale;
        }
    }

    pub fn cells(&self) -> f64 {
        if self.selecting() {
            1.
        } else if self.annotation.is_some() {
            7.
        } else {
            6.
        }
    }

    pub fn button(&mut self, x: f64, width: i32) {
        if self.selecting() || !(0.0..f64::from(width)).contains(&x) {
            return;
        }
        match (x * self.cells() / f64::from(width)) as usize {
            0 => self.eraser = false,
            1 => self.eraser = true,
            2 => self.undo(),
            3 => self.redo(),
            4 => self.pen_only = !self.pen_only,
            5 => self.fit(),
            _ => self.save(),
        }
    }

    pub fn save(&mut self) {
        if let Some(a) = &self.annotation {
            if a.selecting {
                return;
            }
            let status = match a.export(self) {
                Ok(path) => {
                    eprintln!("Saved {}", path.display());
                    "Saved"
                }
                Err(error) => {
                    eprintln!("Screenshot: {error}");
                    "Failed"
                }
            };
            if let Some(a) = &mut self.annotation {
                a.status = status;
            }
        } else if let Err(error) = self.save_note() {
            eprintln!("Quick note: {error}");
        }
    }

    pub fn save_note(&mut self) -> io::Result<()> {
        if self.annotation.is_some() {
            return Ok(());
        }
        if !self.dirty {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&self.note)?;
        if bytes.len() > MAX_BYTES {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)?;
        let dir = fs::File::open(&self.directory)?;
        dir.try_lock()?;
        let path = self.directory.join("ink.json");
        if read(&path)? != self.saved {
            return Err(io::Error::other("ink note changed on disk"));
        }
        let temp = self
            .directory
            .join(format!(".ink.{}.tmp", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        if let Err(error) = file
            .write_all(&bytes)
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&temp, path))
        {
            let _ = fs::remove_file(temp);
            return Err(error);
        }
        self.saved = Some(bytes);
        dir.sync_all()?;
        self.dirty = false;
        Ok(())
    }
}
