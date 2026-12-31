use std::{
    env,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use resvg::usvg::{self, roxmltree};
use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};

const EDGE: u32 = 128;
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SIDE: u32 = 2048;

pub(crate) fn load(name: &str) -> Option<Vec<u8>> {
    let name = name
        .strip_suffix(".png")
        .or_else(|| name.strip_suffix(".svg"))
        .unwrap_or(name);
    if name.is_empty()
        || name.len() > 251
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    {
        return None;
    }

    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let mut data: Vec<_> = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.as_ref().map(|p| p.join(".local/share")))
        .into_iter()
        .collect();
    let dirs = env::var_os("XDG_DATA_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    data.extend(env::split_paths(&dirs).filter(|p| p.is_absolute()));
    let mut roots: Vec<_> = data.iter().map(|p| p.join("icons")).collect();
    if let Some(home) = home {
        roots.insert(1, home.join(".icons"));
    }

    for theme in ["hicolor", "Adwaita"] {
        for size in [
            "128x128",
            "scalable",
            "64x64@2",
            "192x192",
            "256x256",
            "512x512",
            "1024x1024",
            "96x96",
            "72x72",
            "64x64",
            "48x48",
            "36x36",
            "32x32",
            "24x24",
            "22x22",
            "16x16",
            "symbolic",
        ] {
            for root in &roots {
                if let Some(pixels) = find(&root.join(theme).join(size).join("apps"), name) {
                    return Some(pixels);
                }
            }
        }
    }
    data.iter().find_map(|p| find(&p.join("pixmaps"), name))
}

fn find(dir: &Path, name: &str) -> Option<Vec<u8>> {
    ["png", "svg"].into_iter().find_map(|ext| {
        let path = dir.join(format!("{name}.{ext}"));
        let meta = path.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        File::open(path)
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        let mut out = Pixmap::new(EDGE, EDGE)?;
        if ext == "png" {
            // Check IHDR before the decoder allocates the full pixel buffer.
            if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
                return None;
            }
            for offset in [16, 20] {
                let side = u32::from_be_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
                if !(1..=MAX_SIDE).contains(&side) {
                    return None;
                }
            }
            let png = Pixmap::decode_png(&bytes).ok()?;
            out.draw_pixmap(
                0,
                0,
                png.as_ref(),
                &PixmapPaint {
                    quality: FilterQuality::Bilinear,
                    ..Default::default()
                },
                fit(png.width() as f32, png.height() as f32)?,
                None,
            );
        } else {
            let doc = roxmltree::Document::parse_with_options(
                std::str::from_utf8(&bytes).ok()?,
                roxmltree::ParsingOptions {
                    nodes_limit: 16_384,
                    ..Default::default()
                },
            )
            .ok()?;
            // Pattern tiles can allocate independently of the output dimensions.
            if doc
                .descendants()
                .any(|node| node.tag_name().name() == "pattern")
            {
                return None;
            }
            let tree = usvg::Tree::from_xmltree(
                &doc,
                &usvg::Options {
                    max_depth: 32,
                    image_href_resolver: usvg::ImageHrefResolver {
                        resolve_data: Box::new(|_, _, _| None),
                        resolve_string: Box::new(|_, _| None),
                    },
                    ..Default::default()
                },
            )
            .ok()?;
            resvg::render(
                &tree,
                fit(tree.size().width(), tree.size().height())?,
                &mut out.as_mut(),
            );
        }
        out.pixels()
            .iter()
            .any(|p| p.alpha() != 0)
            .then(|| out.take_demultiplied())
    })
}

fn fit(width: f32, height: f32) -> Option<Transform> {
    let side = width.max(height);
    if !(1.0..=MAX_SIDE as f32).contains(&side) {
        return None;
    }
    let edge = EDGE as f32;
    let scale = edge / side;
    Some(Transform::from_row(
        scale,
        0.,
        0.,
        scale,
        (edge - width * scale) / 2.,
        (edge - height * scale) / 2.,
    ))
}
