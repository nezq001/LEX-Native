use super::{rest, with_client_frame, Answer, Resources, Result, Target};
use crate::{
    custom_commands::key,
    native_ocr, screen_accessibility,
    screen_capture::{CaptionButton, Frame},
};
use std::{io, time::Instant};
use windows::Win32::Foundation::RECT;

mod drawn;

pub(super) const VOICE_QUERIES: [&str; 2] = ["где кнопка поиска", "где кнопка фильтра"];

pub(super) fn voice_query(name: &str) -> Option<&'static str> {
    match drawn::Icon::from_key(name)? {
        drawn::Icon::Search => Some(VOICE_QUERIES[0]),
        drawn::Icon::Filter => Some(VOICE_QUERIES[1]),
    }
}

pub(super) fn requested_name(text: &str) -> Option<String> {
    let name = rest(
        text,
        &[
            "подскажи, где находится кнопка",
            "подскажи, где кнопка",
            "где в этом окне кнопка",
            "где находится кнопка",
            "покажи где кнопка",
            "покажи, где кнопка",
            "где кнопка",
            "где находится значок",
            "где значок",
            "найди значок",
            "найди кнопку",
            "покажи кнопку",
        ],
    )?;
    let name = name.trim_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '«' | '»'));
    (!key(name).is_empty() && name.chars().count() <= 80).then(|| name.to_owned())
}

pub(super) async fn find(
    resources: Resources,
    target: Target,
    name: String,
    start: Instant,
) -> Result<Answer> {
    let lookup = name.clone();
    let caption = caption_button(&name);
    let found = tokio::task::spawn_blocking(move || -> io::Result<_> {
        let window = target.window_bounds()?;
        let accessible: Vec<_> = screen_accessibility::button_bounds(target, &lookup)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|bounds| window_position(window, bounds))
            .collect();
        let result = if !accessible.is_empty() {
            (accessible, "window_button_uia")
        } else if let Some(button) = caption {
            let position = target
                .caption_button(button)?
                .and_then(|bounds| window_position(window, bounds));
            (position.into_iter().collect(), "window_button_caption")
        } else {
            (Vec::new(), "window_button_uia")
        };
        if target.window_bounds()? != window {
            return Err(io::Error::other("Окно переместилось. Повторите запрос."));
        }
        Ok(result)
    })
    .await??;
    target.check()?;
    if !found.0.is_empty() {
        let mut answer = reply(&name, &found.0, found.1, start);
        if let Some(caption) = caption.filter(|_| answer.route == "window_button_caption") {
            let icon = match caption {
                CaptionButton::Close => "крестик",
                CaptionButton::Minimize => "горизонтальная черта",
                CaptionButton::Maximize => "квадрат",
                CaptionButton::Restore => "два перекрывающихся квадрата",
            };
            answer
                .reply
                .push_str(&format!(" Значок в заголовке окна — {icon}."));
        }
        return Ok(answer);
    }

    let lookup = key(&name);
    let icon = drawn::Icon::from_key(&lookup);
    let window = target.window_bounds()?;
    let (visual, route, context) = with_client_frame(target, move |frame| {
        let lines = native_ocr::positioned_lines(
            &resources.runtime.join("ocr"),
            &resources.assets.join("models/ocr"),
            frame,
        );
        let lines = match lines {
            Ok(lines) => lines,
            Err(_) if icon.is_some() => Vec::new(),
            Err(error) => return Err(error),
        };
        let labels: Vec<_> = lines
            .into_iter()
            .filter(|line| key(&line.text) == lookup)
            .filter_map(|line| {
                let bounds = line.bounds?;
                let outline = button_outline(frame, bounds)?;
                position(outline, frame.width as i32, frame.height as i32)
            })
            .take(2)
            .collect();
        if !labels.is_empty() {
            return Ok((labels, "window_button_ocr", None));
        }
        let icons = icon
            .map(|icon| drawn::locate(frame, icon))
            .unwrap_or_default();
        let context = icons.first().and_then(|hit| hit.context);
        let route = if context.is_some() {
            "window_button_flat_icon"
        } else {
            "window_button_icon"
        };
        let positions = icons
            .into_iter()
            .filter_map(|hit| position(hit.bounds, frame.width as i32, frame.height as i32))
            .collect();
        Ok((positions, route, context))
    })
    .await?;
    if target.window_bounds()? != window {
        return Err(io::Error::other("Окно переместилось. Повторите запрос.").into());
    }
    let label = match icon {
        Some(icon) if route != "window_button_ocr" && !visual.is_empty() => icon.label(),
        _ => &name,
    };
    let mut answer = reply(label, &visual, route, start);
    if let Some(context) = context.filter(|_| visual.len() == 1) {
        answer.reply.pop();
        answer.reply.push_str(&format!(", {context}."));
    }
    Ok(answer)
}

fn caption_button(name: &str) -> Option<CaptionButton> {
    match key(name).as_str() {
        "свернуть" | "свернуть окно" | "минимизировать окно" | "minimize" => {
            Some(CaptionButton::Minimize)
        }
        "развернуть" | "развернуть окно" | "на весь экран" | "maximize" => {
            Some(CaptionButton::Maximize)
        }
        "восстановить" | "восстановить окно" | "вернуть размер окна" | "restore" => {
            Some(CaptionButton::Restore)
        }
        "закрыть" | "закрыть окно" | "крестик" | "close" => {
            Some(CaptionButton::Close)
        }
        _ => None,
    }
}

fn window_position(window: RECT, button: RECT) -> Option<&'static str> {
    position(
        [
            button.left - window.left,
            button.top - window.top,
            button.right - window.left,
            button.bottom - window.top,
        ],
        window.right - window.left,
        window.bottom - window.top,
    )
}

fn reply(name: &str, positions: &[&str], matched_route: &'static str, start: Instant) -> Answer {
    let (route, reply) = match positions {
        [] => (
            "window_button_missing",
            format!("В активном окне не удалось уверенно найти кнопку «{name}»."),
        ),
        [position] => (
            matched_route,
            format!("Кнопка «{name}» находится {position}."),
        ),
        [first, second, ..] => (
            "window_button_ambiguous",
            if first == second {
                format!("Вижу несколько кнопок «{name}» {first}. Уточните, какая нужна.")
            } else {
                format!("Вижу несколько кнопок «{name}», в том числе {first} и {second}. Уточните, какая нужна.")
            },
        ),
    };
    Answer {
        route,
        backend: None,
        numbered: None,
        elapsed_ms: start.elapsed().as_millis(),
        reply,
    }
}

fn position([left, top, right, bottom]: [i32; 4], width: i32, height: i32) -> Option<&'static str> {
    if left >= right || top >= bottom || width <= 0 || height <= 0 {
        return None;
    }
    let x = (i64::from(left) + i64::from(right)) / 2;
    let y = (i64::from(top) + i64::from(bottom)) / 2;
    let (width, height) = (i64::from(width), i64::from(height));
    if !(0..width).contains(&x) || !(0..height).contains(&y) {
        return None;
    }
    let regions = [
        ["слева вверху", "вверху по центру", "справа вверху"],
        ["слева посередине", "в центре окна", "справа посередине"],
        ["слева внизу", "внизу по центру", "справа внизу"],
    ];
    Some(regions[(y * 3 / height) as usize][(x * 3 / width) as usize])
}

fn button_outline(frame: &Frame, [left, top, right, bottom]: [i32; 4]) -> Option<[i32; 4]> {
    let (width, height) = (frame.width as i32, frame.height as i32);
    if left < 0 || top < 0 || right > width || bottom > height || left >= right || top >= bottom {
        return None;
    }
    let text_height = bottom - top;
    let columns = samples(left, right);
    let rows = samples(top, bottom);
    let horizontal = |y: i32| {
        columns
            .iter()
            .filter(|&&x| contrasting(frame, (x, y - 1), (x, (y + 1).min(height - 1))))
            .count()
            >= 4
    };
    let vertical = |x: i32| {
        rows.iter()
            .filter(|&&y| contrasting(frame, (x - 1, y), ((x + 1).min(width - 1), y)))
            .count()
            >= 4
    };

    // A label needs a compact, coherent outline on four sides. Unframed text
    // and large surrounding panels are insufficient evidence of a button.
    let top_edge = ((top - text_height).max(1)..top)
        .rev()
        .find(|&y| horizontal(y))?;
    let bottom_edge =
        (bottom + 1..=(bottom + text_height).min(height - 1)).find(|&y| horizontal(y))?;
    let side_padding = (text_height * 3).max(12);
    let left_edge = ((left - side_padding).max(1)..left)
        .rev()
        .find(|&x| vertical(x))?;
    let right_edge = (right + 1..=(right + side_padding).min(width - 1)).find(|&x| vertical(x))?;
    Some([left_edge, top_edge, right_edge, bottom_edge])
}

fn samples(start: i32, end: i32) -> [i32; 5] {
    std::array::from_fn(|index| start + (end - start) * (index as i32 + 2) / 8)
}

fn contrasting(frame: &Frame, a: (i32, i32), b: (i32, i32)) -> bool {
    let pixel = |(x, y): (i32, i32)| {
        let offset = (y as usize * frame.width as usize + x as usize) * 3;
        &frame.rgb[offset..offset + 3]
    };
    pixel(a)
        .iter()
        .zip(pixel(b))
        .any(|(a, b)| a.abs_diff(*b) >= 40)
}
