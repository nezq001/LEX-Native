use super::{button_outline, Frame};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Icon {
    Search,
    Filter,
}

impl Icon {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Search => "Поиск",
            Self::Filter => "Фильтр",
        }
    }

    pub(super) fn from_key(name: &str) -> Option<Self> {
        match name {
            "поиск" | "поиска" | "найти" | "лупа" | "лупу" | "search" => {
                Some(Self::Search)
            }
            "фильтр" | "фильтра" | "фильтры" | "фильтрация" | "филтер" | "филтера" | "filter" => {
                Some(Self::Filter)
            }
            _ => None,
        }
    }
}

type Bounds = [i32; 4];
pub(super) struct Hit {
    pub(super) bounds: Bounds,
    pub(super) context: Option<&'static str>,
}

const GRID: usize = 24;
const GAP: u8 = 42;

pub(super) fn locate(frame: &Frame, icon: Icon) -> Vec<Hit> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    if width < 16 || height < 16 {
        return Vec::new();
    }
    let gray: Vec<_> = frame
        .rgb
        .chunks_exact(3)
        .map(|p| ((77 * u32::from(p[0]) + 150 * u32::from(p[1]) + 29 * u32::from(p[2])) >> 8) as u8)
        .collect();
    let mut edges = vec![false; width * height];
    for (y, row) in gray.chunks_exact(width).enumerate() {
        for (x, &pixel) in row.iter().enumerate() {
            let i = y * width + x;
            if x + 1 < width && pixel.abs_diff(gray[i + 1]) >= GAP {
                edges[i] = true;
                edges[i + 1] = true;
            }
            if y + 1 < height && pixel.abs_diff(gray[i + width]) >= GAP {
                edges[i] = true;
                edges[i + width] = true;
            }
        }
    }

    let mut pending = Vec::new();
    let mut pieces = Vec::new();

    for start in 0..edges.len() {
        if edges[start] {
            let bounds = component(&mut edges, &mut pending, start, width, height);
            let (w, h) = dimensions(bounds);
            if (4..=56).contains(&w) && (4..=56).contains(&h) {
                pieces.push(bounds);
            }
        }
    }
    let shapes = Templates::new();
    let mut hits: Vec<_> = pieces
        .iter()
        .copied()
        .filter_map(|bounds| {
            let (w, h) = dimensions(bounds);
            if w.min(h) < 10 || w.max(h) * 3 > w.min(h) * 4 {
                return None;
            }
            let candidate = read_mask(&gray, width, bounds)?;
            let framed = framed_button(frame, bounds);
            let context = if framed.is_none() {
                Some(flat_context(&gray, width, bounds, &pieces)?)
            } else {
                None
            };
            if !shapes.matches(&candidate, icon, context.is_some()) {
                return None;
            }
            Some(Hit {
                bounds: framed.unwrap_or(bounds),
                context,
            })
        })
        .take(2)
        .collect();
    if icon == Icon::Filter && hits.len() < 2 {
        let strokes = horizontal_strokes(&gray, width);
        for bounds in bar_filters(&gray, width, &pieces, &strokes) {
            if hits.iter().any(|hit| {
                let (x, y) = center(bounds);
                let (hx, hy) = center(hit.bounds);
                (x - hx).abs() <= 5 && (y - hy).abs() <= 5
            }) {
                continue;
            }
            hits.push(Hit {
                bounds,
                context: Some("на горизонтальной панели, значок из трёх полос"),
            });
            if hits.len() == 2 {
                break;
            }
        }
    }
    hits
}

fn horizontal_strokes(gray: &[u8], width: usize) -> Vec<Bounds> {
    let mut strokes = Vec::new();
    for y in 2..gray.len() / width - 2 {
        let index = y * width;
        let has_contrast = |x: usize| {
            let here = i16::from(gray[index + x]);
            let above = here - i16::from(gray[index + x - 2 * width]);
            let below = here - i16::from(gray[index + x + 2 * width]);
            (above >= 38 && below >= 38) || (above <= -38 && below <= -38)
        };
        let mut start = None;
        for x in 0..=width {
            if x < width && has_contrast(x) {
                start.get_or_insert(x);
            } else if let Some(left) = start.take() {
                if (5..=24).contains(&(x - left)) {
                    strokes.push([left as i32, y as i32, x as i32, y as i32 + 1]);
                }
            }
        }
    }
    strokes
}

fn bar_filters(gray: &[u8], width: usize, pieces: &[Bounds], strokes: &[Bounds]) -> Vec<Bounds> {
    let mut matches = Vec::new();
    for (index, &top) in strokes.iter().enumerate() {
        let (w, _) = dimensions(top);
        let (_, y) = center(top);
        // Stroke order follows raster order. Only examine the next few rows.
        let nearby = &strokes[index + 1..];
        for (middle_index, &middle) in nearby
            .iter()
            .enumerate()
            .take_while(|(_, bar)| bar[1] <= top[1] + 8)
        {
            let (mw, _) = dimensions(middle);
            let (mx, my) = center(middle);
            let gap = my - y;
            if !(3..=7).contains(&gap)
                || (center(top).0 - mx).abs() * 3 > mw
                || w * 5 < mw * 3
                || w > mw + mw / 2
            {
                continue;
            }
            for &bottom in nearby[middle_index + 1..]
                .iter()
                .take_while(|bar| bar[1] <= middle[1] + 8)
            {
                let (bw, _) = dimensions(bottom);
                let (bx, by) = center(bottom);
                if (by - my - gap).abs() <= 2
                    && by > my + 2
                    && (bx - mx).abs() * 4 <= mw
                    && bw * 4 <= mw * 3
                    && bw * 3 >= mw
                {
                    let bounds = [
                        top[0].min(middle[0]),
                        top[1],
                        top[2].max(middle[2]),
                        bottom[3],
                    ];
                    if internal_toolbar(gray, width, bounds, pieces) {
                        matches.push(bounds);
                        break;
                    }
                }
            }
        }
    }
    matches
}

fn dimensions([left, top, right, bottom]: Bounds) -> (i32, i32) {
    (right - left, bottom - top)
}

fn center([left, top, right, bottom]: Bounds) -> (i32, i32) {
    ((left + right) / 2, (top + bottom) / 2)
}

fn framed_button(frame: &Frame, [left, top, right, bottom]: Bounds) -> Option<Bounds> {
    let button = button_outline(frame, [left, top, right, bottom])?;
    let padding = [
        left - button[0],
        top - button[1],
        button[2] - right,
        button[3] - bottom,
    ];
    (padding.iter().all(|&gap| gap >= 2)
        && (padding[0] - padding[2]).abs() * 2 <= right - left
        && (padding[1] - padding[3]).abs() * 2 <= bottom - top)
        .then_some(button)
}

fn flat_context(
    gray: &[u8],
    width: usize,
    bounds: Bounds,
    pieces: &[Bounds],
) -> Option<&'static str> {
    let (x, y) = center(bounds);
    let (w, h) = dimensions(bounds);
    let size = w.max(h);
    let frame_edge = x.min(width as i32 - x);
    if frame_edge <= size * 2 && has_two_peers(pieces, (x, y), size, true) {
        return Some("на вертикальной панели");
    }
    if has_field_chrome(gray, width, bounds)
        && pieces.iter().any(|&piece| {
            let (px, py) = center(piece);
            (size..=size * 3).contains(&(x - px)) && (py - y).abs() <= h / 2
        })
    {
        return Some("у правого края поля");
    }
    let height = gray.len() as i32 / width as i32;
    if (y.min(height - y) <= 3 * size && has_two_peers(pieces, (x, y), size, false))
        || internal_toolbar(gray, width, bounds, pieces)
    {
        return Some("на горизонтальной панели");
    }
    None
}

fn internal_toolbar(gray: &[u8], width: usize, bounds: Bounds, pieces: &[Bounds]) -> bool {
    let (x, y) = center(bounds);
    let (w, h) = dimensions(bounds);
    let size = w.max(h).max(12);
    let mut sides = [false; 2];
    for &piece in pieces {
        let (px, py) = center(piece);
        let (pw, ph) = dimensions(piece);
        let offset = px - x;
        if (size..=size * 5).contains(&offset.abs())
            && (py - y).abs() <= size / 3
            && (size / 2..=size * 2).contains(&pw)
            && (size / 2..=size * 2).contains(&ph)
        {
            sides[usize::from(offset > 0)] = true;
        }
    }
    if !sides.into_iter().all(|side| side) {
        return false;
    }

    let width = width as i32;
    let height = gray.len() as i32 / width;
    let bottom = bounds[3];
    if x - size * 2 < 0 || x + size * 2 >= width {
        return false;
    }
    let pixel = |column: i32, row: i32| gray[(row * width + column) as usize];
    // A continuous divider below the row adds context for toolbars inside a
    // window. An icon inside the following text field lacks flanking peers.
    ((bottom + 2)..=(bottom + size).min(height - 2)).any(|row| {
        (-4..=4)
            .filter(|step| {
                let column = x + step * size / 2;
                pixel(column, row - 1).abs_diff(pixel(column, row + 1)) >= 11
            })
            .count()
            >= 8
    })
}

fn has_two_peers(pieces: &[Bounds], (x, y): (i32, i32), size: i32, vertical: bool) -> bool {
    let mut first: Option<i32> = None;
    for &piece in pieces {
        let (px, py) = center(piece);
        let (w, h) = dimensions(piece);
        let (along, across) = if vertical {
            (py - y, px - x)
        } else {
            (px - x, py - y)
        };
        if across.abs() <= size / 3
            && (size..=size * 6).contains(&along.abs())
            && (size / 2..=size * 3 / 2).contains(&w)
            && (size / 2..=size * 3 / 2).contains(&h)
        {
            if let Some(previous) = first {
                if (along - previous).abs() >= size {
                    return true;
                }
            } else {
                first = Some(along);
            }
        }
    }
    false
}

fn has_field_chrome(gray: &[u8], width: usize, [left, top, right, bottom]: Bounds) -> bool {
    let width = width as i32;
    let height = gray.len() as i32 / width;
    let size = (right - left).max(bottom - top);
    let pixel = |x: i32, y: i32| gray[(y * width + x) as usize];
    let horizontal = |y: i32| {
        (1..=5).all(|step| {
            let x = right - size * step / 2;
            pixel(x, y - 1).abs_diff(pixel(x, y + 1)) >= 11
        })
    };
    if right - size * 5 / 2 < 0
        || !((top - size).max(1)..top).any(horizontal)
        || !(bottom..=(bottom + size).min(height - 2)).any(horizontal)
    {
        return false;
    }
    (right..=(right + size / 2).min(width - 2)).any(|x| {
        (1..=3).all(|step| {
            let y = top + step * (bottom - top) / 4;
            pixel(x - 1, y).abs_diff(pixel(x + 1, y)) >= 11
        })
    })
}

fn component(
    edges: &mut [bool],
    pending: &mut Vec<usize>,
    start: usize,
    width: usize,
    height: usize,
) -> [i32; 4] {
    edges[start] = false;
    pending.push(start);
    let (mut left, mut right) = (width, 0);
    let (mut top, mut bottom) = (height, 0);
    while let Some(index) = pending.pop() {
        let (x, y) = (index % width, index / width);
        left = left.min(x);
        right = right.max(x);
        top = top.min(y);
        bottom = bottom.max(y);
        for row in y.saturating_sub(1)..=(y + 1).min(height - 1) {
            for column in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                let neighbor = row * width + column;
                if edges[neighbor] {
                    edges[neighbor] = false;
                    pending.push(neighbor);
                }
            }
        }
    }
    [left as i32, top as i32, right as i32 + 1, bottom as i32 + 1]
}

type Mask = [bool; GRID * GRID];

fn read_mask(gray: &[u8], width: usize, [left, top, right, bottom]: [i32; 4]) -> Option<Mask> {
    if left < 2
        || top < 2
        || right as usize + 1 >= width
        || bottom as usize + 1 >= gray.len() / width
    {
        return None;
    }
    let pixel = |x: i32, y: i32| gray[y as usize * width + x as usize];
    let mut perimeter = [0; 36];
    // Require a uniform field around the glyph, separately from the outer button edge.
    for i in 0..=8 {
        let x = left + i * (right - left - 1) / 8;
        let y = top + i * (bottom - top - 1) / 8;
        perimeter[(i as usize * 4)..(i as usize * 4 + 4)].copy_from_slice(&[
            pixel(x, top - 2),
            pixel(x, bottom + 1),
            pixel(left - 2, y),
            pixel(right + 1, y),
        ]);
    }
    perimeter.sort_unstable();
    let background = perimeter[perimeter.len() / 2];
    if perimeter
        .iter()
        .filter(|p| p.abs_diff(background) < 20)
        .count()
        < 27
    {
        return None;
    }
    Some(std::array::from_fn(|i| {
        let x = left + ((2 * (i % GRID) + 1) as i32 * (right - left)) / (2 * GRID as i32);
        let y = top + ((2 * (i / GRID) + 1) as i32 * (bottom - top)) / (2 * GRID as i32);
        pixel(x, y).abs_diff(background) >= GAP
    }))
}

struct Templates {
    search: [Mask; 7],
    filter: [Mask; 9],
    circle: Mask,
}

impl Templates {
    fn new() -> Self {
        Self {
            search: std::array::from_fn(|index| {
                if index >= 4 {
                    let stroke = [0.035, 0.050, 0.066][index - 4];
                    return mask(|x, y| {
                        let lens = ((x - 0.395).powi(2) + ((y - 0.402) * 0.94).powi(2)).sqrt();
                        (lens - 0.325).abs() <= stroke
                            || near((x, y), (0.64, 0.64), (0.94, 0.94), stroke)
                    });
                }
                let stroke = [0.036, 0.052, 0.073, 0.091][index];
                mask(|x, y| {
                    circle(x, y, 0.37, 0.29, stroke)
                        || near((x, y), (0.59, 0.59), (0.92, 0.92), stroke)
                })
            }),
            filter: std::array::from_fn(|index| {
                if index >= 6 {
                    let stroke = [0.035, 0.050, 0.065][index - 6];
                    return mask(|x, y| {
                        [
                            (0.10, 0.11),
                            (0.90, 0.11),
                            (0.61, 0.58),
                            (0.61, 0.89),
                            (0.41, 0.89),
                            (0.41, 0.58),
                            (0.10, 0.11),
                        ]
                        .windows(2)
                        .any(|side| near((x, y), side[0], side[1], stroke))
                    });
                }
                let (stroke, stem) = [
                    (0.045, 0.77),
                    (0.068, 0.77),
                    (0.085, 0.77),
                    (0.035, 0.90),
                    (0.051, 0.90),
                    (0.068, 0.90),
                ][index];
                mask(|x, y| {
                    [
                        (0.10, 0.11),
                        (0.90, 0.11),
                        (0.61, 0.48),
                        (0.61, 0.90),
                        (0.40, stem),
                        (0.40, 0.48),
                        (0.10, 0.11),
                    ]
                    .windows(2)
                    .any(|side| near((x, y), side[0], side[1], stroke))
                })
            }),
            circle: mask(|x, y| circle(x, y, 0.50, 0.40, 0.083)),
        }
    }

    fn matches(&self, candidate: &Mask, icon: Icon, flat: bool) -> bool {
        let compare = |template: &Mask| {
            let exact = dice(candidate, template);
            if flat {
                // Thin strokes shift by one normalized sample between scales.
                // Exact overlap remains a separate lower bound.
                let tolerant = nearby_overlap(candidate, template);
                (exact + tolerant) / 2
            } else {
                exact
            }
        };
        let score = |templates: &[Mask]| templates.iter().map(compare).max().unwrap_or(0);
        let (wanted, other) = match icon {
            Icon::Search => {
                // Plus or minus in the lens signals zoom rather than search.
                if (7..11).any(|y| (7..11).any(|x| candidate[y * GRID + x])) {
                    return false;
                }
                (score(&self.search), score(&self.filter))
            }
            Icon::Filter => (score(&self.filter), score(&self.search)),
        };

        let templates = match icon {
            Icon::Search => &self.search[..],
            Icon::Filter => &self.filter[..],
        };
        let flat_agreement = !flat
            || templates.iter().any(|template| {
                dice(candidate, template) >= 61 && nearby_overlap(candidate, template) >= 87
            });
        wanted >= 78 && wanted >= other.max(compare(&self.circle)) + 13 && flat_agreement
    }
}

fn mask(draw: impl Fn(f32, f32) -> bool) -> Mask {
    std::array::from_fn(|i| {
        draw(
            ((i % GRID) as f32 + 0.5) / GRID as f32,
            ((i / GRID) as f32 + 0.5) / GRID as f32,
        )
    })
}

fn circle(x: f32, y: f32, center: f32, radius: f32, stroke: f32) -> bool {
    (((x - center).powi(2) + (y - center).powi(2)).sqrt() - radius).abs() <= stroke
}

fn near(point: (f32, f32), start: (f32, f32), end: (f32, f32), stroke: f32) -> bool {
    let (dx, dy) = (end.0 - start.0, end.1 - start.1);
    let (x, y) = (point.0 - start.0, point.1 - start.1);
    let t = ((x * dx + y * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (x - t * dx).powi(2) + (y - t * dy).powi(2) <= stroke * stroke
}

fn dice(candidate: &Mask, template: &Mask) -> u32 {
    let mut union_size = 0;
    let mut intersection = 0;
    for (&a, &b) in candidate.iter().zip(template) {
        union_size += u32::from(a) + u32::from(b);
        intersection += u32::from(a && b);
    }
    (200 * intersection).checked_div(union_size).unwrap_or(0)
}

fn nearby_overlap(a: &Mask, b: &Mask) -> u32 {
    let mut total = 0;
    let mut matched = 0;
    for (from, to) in [(a, b), (b, a)] {
        for (index, &pixel) in from.iter().enumerate() {
            if !pixel {
                continue;
            }
            total += 1;
            let x = index % GRID;
            let y = index / GRID;
            let horizontal =
                (x.saturating_sub(1)..=(x + 1).min(GRID - 1)).any(|column| to[y * GRID + column]);
            let vertical =
                (y.saturating_sub(1)..=(y + 1).min(GRID - 1)).any(|row| to[row * GRID + x]);
            matched += u32::from(horizontal || vertical);
        }
    }
    (100u32 * matched).checked_div(total).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_filter_requires_toolbar_even_when_a_decorative_glyph_matches() {
        let (width, height) = (200, 160);
        let mut gray = vec![245; width * height];
        let mut rect = |left, top, w, h, color| {
            for y in top..top + h {
                gray[y * width + left..y * width + left + w].fill(color);
            }
        };
        for top in [36, 121] {
            rect(92, top, 16, 1, 24);
            rect(94, top + 4, 12, 1, 24);
            rect(97, top + 8, 6, 1, 24);
        }
        // Real toolbar peers, a divider, then an identical standalone decoration.
        rect(68, 34, 12, 12, 24);
        rect(120, 34, 12, 12, 24);
        rect(60, 50, 80, 1, 201);
        // A toolbar menu glyph with nearly equal lines is not a filter.
        rect(92, 76, 16, 1, 24);
        rect(92, 80, 16, 1, 24);
        rect(93, 84, 14, 1, 24);
        rect(68, 74, 12, 12, 24);
        rect(120, 74, 12, 12, 24);
        rect(60, 90, 80, 1, 201);
        let frame = Frame {
            width: width as u32,
            height: height as u32,
            rgb: gray.into_iter().flat_map(|pixel| [pixel; 3]).collect(),
        };
        let hits = locate(&frame, Icon::Filter);
        assert_eq!(hits.len(), 1);
        assert_eq!(center(hits[0].bounds), (100, 40));
        assert!(hits[0].context.unwrap().contains("трёх полос"));
    }
}
