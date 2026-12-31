use std::cell::Cell;

use smithay::{
    output::Output,
    utils::{Logical, Physical, Rectangle, Size, Transform},
};

use crate::Result;

const LIMIT: usize = 8;

#[derive(Clone, Copy, PartialEq)]
struct Geometry {
    size: Size<i32, Physical>,
    transform: Transform,
    scale: f64,
}

struct Occlusion {
    specs: Vec<Rectangle<i32, Physical>>,
    cache: Cell<(Geometry, Rectangle<i32, Logical>)>,
}

pub(crate) fn parse(raw: &str) -> Result<Rectangle<i32, Physical>> {
    let mut fields = raw.split(',');
    let mut next = || -> Result<i32> {
        Ok(fields
            .next()
            .ok_or("expected X,Y,WIDTH,HEIGHT")?
            .trim()
            .parse()?)
    };
    let (x, y, w, h) = (next()?, next()?, next()?, next()?);
    if fields.next().is_some()
        || x < 0
        || y < 0
        || w <= 0
        || h <= 0
        || x.checked_add(w).is_none()
        || y.checked_add(h).is_none()
    {
        return Err("invalid occlusion rectangle".into());
    }
    Ok(Rectangle::new((x, y).into(), (w, h).into()))
}

impl Geometry {
    fn current(output: &Output) -> Self {
        Self {
            size: output.current_mode().unwrap().size,
            transform: output.current_transform(),
            scale: output.current_scale().fractional_scale(),
        }
    }

    fn area(self, specs: &[Rectangle<i32, Physical>]) -> Option<Rectangle<i32, Logical>> {
        let viewport = Rectangle::from_size(
            self.transform
                .transform_size(self.size)
                .to_f64()
                .to_logical(self.scale)
                .to_i32_round::<i32>(),
        );
        let mut obstacles = [viewport; LIMIT];
        let mut count = 0;
        for &spec in specs {
            if !Rectangle::from_size(self.size).contains_rect(spec) {
                return None;
            }
            let rect = self.transform.transform_rect_in(spec, &self.size);
            let bounds = Rectangle::from_extremities(
                rect.loc
                    .to_f64()
                    .to_logical(self.scale)
                    .to_i32_floor::<i32>(),
                (rect.loc + rect.size)
                    .to_f64()
                    .to_logical(self.scale)
                    .to_i32_ceil::<i32>(),
            );
            if let Some(clipped) = viewport.intersection(bounds) {
                obstacles[count] = clipped;
                count += 1;
            }
        }

        let obstacles = &obstacles[..count];
        // A maximal rectangle ends at the viewport or an obstacle on each side.
        let mut best = None;
        let mut rank = (0_i64, 0, 0);
        for top in std::iter::once(0).chain(obstacles.iter().map(|r| r.loc.y + r.size.h)) {
            for left in std::iter::once(0).chain(obstacles.iter().map(|r| r.loc.x + r.size.w)) {
                for right in
                    std::iter::once(viewport.size.w).chain(obstacles.iter().map(|r| r.loc.x))
                {
                    let width = right - left;
                    if width < 320 {
                        continue;
                    }
                    let bottom = obstacles
                        .iter()
                        .filter(|r| {
                            r.loc.x < right && r.loc.x + r.size.w > left && r.loc.y + r.size.h > top
                        })
                        .map(|r| r.loc.y)
                        .min()
                        .unwrap_or(viewport.size.h);
                    let height = bottom - top;
                    let score = (i64::from(width) * i64::from(height), -top, -left);
                    if height >= 240 && score > rank {
                        rank = score;
                        best = Some(Rectangle::new((left, top).into(), (width, height).into()));
                    }
                }
            }
        }
        best
    }
}

pub(crate) fn install(output: &Output, specs: Vec<Rectangle<i32, Physical>>) -> Result<()> {
    if specs.is_empty() {
        return Ok(());
    }
    if specs.len() > LIMIT {
        return Err("at most 8 occlusions per output".into());
    }
    let geometry = Geometry::current(output);
    let area = geometry
        .area(&specs)
        .ok_or("occlusions must fit the output and leave at least 320x240 logical pixels")?;
    output.user_data().insert_if_missing(|| Occlusion {
        specs,
        cache: Cell::new((geometry, area)),
    });
    Ok(())
}

pub(crate) fn usable(output: &Output) -> Rectangle<i32, Logical> {
    let Some(data) = output.user_data().get::<Occlusion>() else {
        return Rectangle::from_size(crate::outputs::logical_size(output));
    };
    let geometry = Geometry::current(output);
    let (cached, area) = data.cache.get();
    if cached == geometry {
        return area;
    }
    let area = geometry
        .area(&data.specs)
        .unwrap_or_else(|| Rectangle::from_size(crate::outputs::logical_size(output)));
    data.cache.set((geometry, area));
    area
}

pub(crate) fn fits(
    output: &Output,
    size: Size<i32, Physical>,
    transform: Transform,
    scale: f64,
) -> bool {
    output.user_data().get::<Occlusion>().is_none_or(|data| {
        Geometry {
            size,
            transform,
            scale,
        }
        .area(&data.specs)
        .is_some()
    })
}
