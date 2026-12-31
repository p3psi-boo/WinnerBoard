use std::collections::{BTreeMap, BTreeSet};

use pangocairo::{
    cairo::{Context, Format, ImageSurface},
    functions::{create_layout, show_layout},
    pango::{FontDescription, SCALE, Weight},
};
use pocket_runtime::pocket_package::pak;
use pocketjs_core::{
    Ui,
    spec::{
        NodeType, ROOT_ID,
        font_atlas::{CMAP_ENTRY_SIZE, FLAG_BOLD, HEADER_SIZE},
    },
    text::{Atlas, Coverage},
};

use crate::Result;

struct Slot {
    header: Vec<u8>,
    original: Option<Coverage>,
    family: &'static str,
}

pub struct Glyphs(BTreeMap<u8, Slot>);

impl Glyphs {
    pub fn new(pak: &[u8]) -> Self {
        // install_assets already validated these atlases. Only retain their original
        // headers and cmaps; the live atlas owns all the baked coverage cells.
        Self(
            pak::entries(pak)
                .filter(|entry| entry.key.starts_with("ui:font.") && entry.key.len() > 8)
                .map(|entry| {
                    let b = entry.blob;
                    let count = u16::from_le_bytes([b[6], b[7]]) as usize;
                    (
                        b[12],
                        Slot {
                            header: b[..HEADER_SIZE + CMAP_ENTRY_SIZE * count].to_vec(),
                            original: None,
                            family: "Sans",
                        },
                    )
                })
                .collect(),
        )
    }

    pub fn fill(&mut self, ui: &mut Ui, family: &'static str) -> Result<bool> {
        let mut used = BTreeMap::<u8, BTreeSet<char>>::new();
        let mut nodes = vec![ROOT_ID];
        while let Some(mut id) = nodes.pop() {
            nodes.extend_from_slice(ui.node_children(id));
            let Some(text) = ui.node_text(id).filter(|text| !text.is_ascii()) else {
                continue;
            };
            // PocketJS shapes inline text descendants as one run in the outer Text's font.
            while ui.node_type(ui.node_parent(id)) == Some(NodeType::Text as u8) {
                id = ui.node_parent(id);
            }
            let Some(style) = ui.resolved_style(id) else {
                continue;
            };
            let slot = style.font_slot as u8;
            let (Some(font), Some(atlas)) = (self.0.get(&slot), ui.font_atlas(slot)) else {
                continue;
            };
            let base = u16::from_le_bytes([font.header[6], font.header[7]]);
            let chars = used.entry(slot).or_default();
            for ch in text.chars().filter(|ch| !ch.is_control()) {
                if chars.len() >= 512 {
                    break;
                }
                if atlas.lookup(ch as u32).is_none_or(|(gid, _)| gid >= base) {
                    chars.insert(ch);
                }
            }
        }
        let mut changed = false;
        // A newly visible slot with baked ASCII won't trigger a glyph miss.
        for (&slot, font) in &self.0 {
            if font.family != family && ui.font_atlas(slot).is_some() {
                used.entry(slot).or_default();
            }
        }
        for (slot, chars) in used {
            let font = self.0.get_mut(&slot).unwrap();
            let atlas = ui.font_atlas(slot).unwrap();
            let switching = family != font.family;
            let header = &font.header;
            let base = u16::from_le_bytes([font.header[6], font.header[7]]);
            let cell = atlas.bytes_per_row() * atlas.coverage_height() as usize;
            let count = chars
                .len()
                .min(524_288 / cell)
                .min((u16::MAX - base) as usize);
            let chars = chars.iter().copied().take(count);
            if atlas.glyph_count < base
                || !switching && chars.clone().all(|ch| atlas.lookup(ch as u32).is_some())
            {
                continue;
            }
            let mut blob = header.clone();
            blob[6..8].copy_from_slice(&(base + count as u16).to_le_bytes());
            let bitmap = blob.len() + count * CMAP_ENTRY_SIZE;
            blob.resize(bitmap, 0);
            let original = font.original.as_ref().unwrap_or(&atlas.bitmap);
            let cells = if switching { original } else { &atlas.bitmap };
            blob.extend_from_slice(&cells[..base as usize * cell]);
            if family != "Sans" {
                let mut glyph = Vec::with_capacity(cell);
                let (map, pixels) = blob.split_at_mut(bitmap);
                for row in map[HEADER_SIZE..header.len()]
                    .as_chunks_mut::<CMAP_ENTRY_SIZE>()
                    .0
                {
                    let code = u32::from_le_bytes([row[0], row[1], row[2], row[3]]);
                    let Some(ch) = char::from_u32(code).filter(|ch| !ch.is_control()) else {
                        continue;
                    };
                    let gid = u16::from_le_bytes([row[4], row[5]]) as usize;
                    row[6] = if switching {
                        glyph.clear();
                        let advance = rasterize(atlas, family, ch, &mut glyph)?;
                        pixels[gid * cell..(gid + 1) * cell].copy_from_slice(&glyph);
                        advance
                    } else {
                        atlas.lookup(code).unwrap().1
                    };
                    row[7] = 0;
                }
            }
            for (i, ch) in chars.enumerate() {
                let advance =
                    if let Some((gid, advance)) = atlas.lookup(ch as u32).filter(|_| !switching) {
                        blob.extend_from_slice(atlas.glyph_rows(gid));
                        advance
                    } else {
                        rasterize(atlas, family, ch, &mut blob)?
                    };
                let start = header.len() + i * CMAP_ENTRY_SIZE;
                blob[start..start + 4].copy_from_slice(&(ch as u32).to_le_bytes());
                blob[start + 4..start + 6].copy_from_slice(&(base + i as u16).to_le_bytes());
                blob[start + 6] = advance;
            }
            blob[HEADER_SIZE..bitmap]
                .as_chunks_mut::<CMAP_ENTRY_SIZE>()
                .0
                .sort_unstable_by_key(|row| u32::from_le_bytes([row[0], row[1], row[2], row[3]]));
            if switching && family != "Sans" && font.original.is_none() {
                font.original = Some(atlas.bitmap.clone());
            }
            if !ui.load_font_atlas(&blob) {
                return Err("invalid font atlas".into());
            }
            if family == "Sans" {
                font.original = None;
            }
            font.family = family;
            changed = true;
        }
        Ok(changed)
    }
}

fn rasterize(atlas: &Atlas, family: &str, ch: char, blob: &mut Vec<u8>) -> Result<u8> {
    let width = atlas.coverage_width() as i32;
    let height = atlas.coverage_height() as i32;
    let density = atlas.raster_density as i32;
    let baseline = atlas.baseline as i32 * density;
    let image = ImageSurface::create(Format::A8, width, height)?;
    let ctx = Context::new(&image)?;
    let layout = create_layout(&ctx);
    let mut font = FontDescription::from_string(family);
    font.set_absolute_size((baseline * SCALE) as f64);
    if atlas.flags & FLAG_BOLD != 0 {
        font.set_weight(Weight::Bold);
    }
    layout.set_font_description(Some(&font));
    layout.set_text(ch.encode_utf8(&mut [0; 4]));
    let (ink, logical) = layout.pixel_extents();
    let advance = logical.width().clamp(1, width);
    let top =
        (baseline - layout.baseline() / SCALE + ink.y()).clamp(0, (height - ink.height()).max(0));
    ctx.move_to(
        ((advance - ink.width()).max(0) / 2 - ink.x()) as f64,
        (top - ink.y()) as f64,
    );
    show_layout(&ctx, &layout);
    ctx.status()?;
    let stride = image.stride() as usize;
    image.with_data(|data| {
        for row in data.chunks_exact(stride) {
            blob.extend_from_slice(&row[..width as usize]);
        }
    })?;
    Ok(((advance + density - 1) / density) as u8)
}
