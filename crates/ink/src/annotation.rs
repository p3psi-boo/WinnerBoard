use crate::{Result, document::Document, paint};
use pangocairo::cairo::{Context, Format, ImageSurface};
use std::{
    env, fs,
    io::Read,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    time::SystemTime,
};

pub struct Annotation {
    pub image: ImageSurface,
    pub crop: [i32; 4],
    pub selecting: bool,
    pub status: &'static str,
}

impl Annotation {
    pub fn receive(w: i32, h: i32, selecting: bool) -> Result<Self> {
        if !(1..=4096).contains(&w) || !(1..=4096).contains(&h) {
            return Err("invalid screenshot dimensions".into());
        }
        let mut pixels = vec![0; (w * h * 4) as usize];
        let mut input = std::io::stdin().lock();
        input.read_exact(&mut pixels)?;
        if input.read(&mut [0])? != 0 {
            return Err("trailing screenshot data".into());
        }
        Ok(Self {
            image: ImageSurface::create_for_data(pixels, Format::Rgb24, w, h, w * 4)?,
            crop: [0, 0, w, h],
            selecting,
            status: "Save",
        })
    }

    pub fn export(&self, document: &Document) -> Result<PathBuf> {
        let directory = env::var_os("XDG_PICTURES_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join("Pictures"))
            })
            .ok_or("no pictures directory")?;
        let [_, _, w, h] = self.crop;
        let image = ImageSurface::create(Format::Rgb24, w, h)?;
        paint::content(document, &Context::new(&image)?)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        let path = directory.join(format!("WinnerBoard-{stamp}-{}.png", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let result = image
            .write_to_png(&mut file)
            .map_err(std::io::Error::other)
            .and_then(|_| file.sync_all());
        if let Err(error) = result {
            let _ = fs::remove_file(&path);
            return Err(error.into());
        }
        Ok(path)
    }
}
