//! Cancellable keyboard-free pointer motion, using only Win32 cursor coordinates.
use std::{
    io,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
        },
        WindowsAndMessaging::{GetClipCursor, GetCursorPos, SetCursorPos},
    },
};

const MAX_DISTANCE: u16 = 4000;
const PIXELS_PER_SECOND: u128 = 240;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Movement {
    direction: (i32, i32),
    pixels: u16,
}

fn arguments(text: &str) -> Option<((i32, i32), String)> {
    let text = text.trim().to_lowercase();
    if text.ends_with('?') {
        return None;
    }
    let text = text
        .trim_end_matches(['.', '!'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let tail = [
        "перемести курсор ",
        "переместить курсор ",
        "переместите курсор ",
        "перевести курсор ",
        "сдвинь курсор ",
        "подвинь курсор ",
        "курсор ",
    ]
    .into_iter()
    .find_map(|prefix| text.strip_prefix(prefix))?;
    let tail = ["в ", "на "]
        .into_iter()
        .find_map(|prefix| {
            tail.strip_prefix(prefix)
                .map(|rest| format!("{}{rest}", prefix.trim()))
        })
        .unwrap_or_else(|| tail.to_owned());
    let (direction, distance) = tail.split_once(' ').unwrap_or((&tail, ""));
    let direction = match direction {
        "влево" | "налево" => (-1, 0),
        "вправо" | "направо" => (1, 0),
        "вверх" => (0, -1),
        "вниз" => (0, 1),
        _ => return None,
    };
    let distance = distance.strip_prefix("на ").unwrap_or(distance);
    let distance = [" пиксель", " пикселя", " пикселе", " пиксели", " пикселей"]
        .into_iter()
        .find_map(|suffix| distance.strip_suffix(suffix))
        .unwrap_or(distance)
        .trim();
    Some((direction, distance.to_owned()))
}

pub(crate) fn parse(text: &str) -> Option<io::Result<Movement>> {
    let (direction, distance) = arguments(text)?;
    let pixels = distance.parse().ok().or_else(|| {
        if let Some(rest) = distance.strip_prefix("тысячу") {
            crate::spoken_numbers::parse(&format!("тысяча{rest}"), false)
        } else {
            crate::spoken_numbers::parse(&distance, false)
        }
    });
    Some(
        pixels
            .filter(|n| (1..=MAX_DISTANCE).contains(n))
            .map(|pixels| Movement { direction, pixels })
            .ok_or_else(|| {
                io::Error::other(format!(
                    "Назовите расстояние от 1 до {MAX_DISTANCE} пикселей."
                ))
            }),
    )
}

pub(crate) fn agrees(first: &str, second: &str) -> bool {
    let movement = |text| parse(text).and_then(Result::ok);
    movement(first).is_some_and(|command| movement(second) == Some(command))
}

// In a finalized wake command this observed Vosk spelling can still carry
// an unambiguous pointer request. Do not treat it as a general command alias.
pub(crate) fn confirmed_wake_command(text: &str) -> Option<String> {
    let text = text.trim().to_lowercase();
    let command = text
        .strip_prefix("примеси курсор ")
        .map(|tail| format!("перемести курсор {tail}"))
        .unwrap_or(text);
    parse(&command).and_then(Result::ok).map(|_| command)
}

/// Accept a full second-pass result only with its own wake word. A complete
/// Vosk command or an explicit direction in the first pass can veto the retry.
pub(crate) fn recover_wake_transcript(preview: &str, full: &str) -> Option<String> {
    let command = crate::voice_input::strip_wake_word(full)?;
    if wake_veto(preview) {
        return None;
    }
    if let Some(agreed) = confirm_wake_transcript(preview, command) {
        return Some(agreed);
    }
    let candidate = parse(command)?.ok()?;
    if let Some(preview) = confirmed_wake_command(preview) {
        return agrees(&preview, command).then(|| command.to_owned());
    }
    if let Some((direction, distance)) = arguments(preview) {
        if direction != candidate.direction
            || distance.split_whitespace().any(|word| {
                word.chars().any(|ch| ch.is_ascii_digit())
                    || crate::spoken_numbers::parse(word, false).is_some()
            }) && !wake_retry(preview, command)
        {
            return None;
        }
    }
    Some(command.to_owned())
}

pub(crate) fn recover_same_utterance(preview: &str, whole: &str, cropped: &str) -> Option<String> {
    let whole = crate::voice_input::strip_wake_word(whole).unwrap_or(whole);
    let command = crate::voice_input::strip_wake_word(cropped).unwrap_or(cropped);
    if !wake_veto(preview) && (wake_retry(preview, command) || agrees(whole, command)) {
        // The caller verified the original acoustic wake boundary. Use the
        // full-result checks to preserve any parameters still present in Vosk.
        recover_wake_transcript(preview, &format!("Лекс {command}"))
    } else {
        None
    }
}

// Route only recognizable pointer commands to the bounded retry.
pub(crate) fn wake_cursor_command(text: &str) -> bool {
    if text.trim_end().ends_with('?') || wake_veto(text) {
        return false;
    }
    let normalized = crate::custom_commands::key(text);
    if normalized.starts_with("курсор ") {
        return arguments(text).is_some();
    }
    [
        "перемести ",
        "переместить ",
        "переместите ",
        "перевести ",
        "сдвинь ",
        "подвинь ",
        "примеси ",
    ]
    .into_iter()
    .filter_map(|prefix| normalized.strip_prefix(prefix))
    .any(|target| target.starts_with("курсор ") || target.starts_with("крусор "))
}

pub(crate) fn wake_cursor_hint(text: &str) -> bool {
    crate::custom_commands::key(text)
        .split_whitespace()
        .any(|word| matches!(word, "курсор" | "крусор" | "курсором"))
}

fn wake_veto(text: &str) -> bool {
    text.contains(['«', '»', '"'])
        || crate::custom_commands::key(text)
            .split_whitespace()
            .any(|word| matches!(word, "не" | "нельзя" | "никогда" | "отмена" | "стоп"))
}

fn confirm_wake_transcript(preview: &str, transcript: &str) -> Option<String> {
    let preview = confirmed_wake_command(preview)?;
    let transcript = transcript.trim().to_lowercase();
    let transcript = transcript
        .strip_prefix("перемести крусор ")
        .map(|tail| format!("перемести курсор {tail}"))
        .unwrap_or(transcript);
    agrees(&preview, &transcript).then_some(transcript)
}

// A short crop sometimes damages the verb or noun while preserving the
// operands. Accept these observed spellings only alongside Vosk's direction.
pub(crate) fn recover_russian_crop(preview: &str, text: &str) -> Option<String> {
    if wake_veto(preview) {
        return None;
    }
    let text = text.trim().to_lowercase();
    let mut words = text.split_whitespace();
    let verb = words.next()?;
    let noun = words.next()?;
    if !matches!(verb, "перемеси" | "примеси" | "вмеси" | "перемести")
        || !matches!(noun, "курсор" | "крусор" | "круцору" | "cursor")
    {
        return None;
    }
    let candidate = format!("перемести курсор {}", words.collect::<Vec<_>>().join(" "));
    wake_retry(preview, &candidate).then_some(candidate)
}

// The wake detector has already confirmed the name. Keep the first
// decoder's direction and use a complete retry only if the distance was lost.
pub(crate) fn wake_retry(preview: &str, retry: &str) -> bool {
    let Some(Ok(movement)) = parse(retry) else {
        return false;
    };
    agrees(preview, retry)
        || arguments(preview).is_some_and(|(direction, distance)| {
            direction == movement.direction
                && matches!(
                    distance.as_str(),
                    "" | "на" | "пиксель" | "пикселя" | "пикселей"
                )
        })
}

pub(crate) fn is_stop(text: &str) -> bool {
    let text = crate::voice_input::strip_wake_word(text).unwrap_or(text);
    crate::custom_commands::key(text) == "стоп"
}

#[derive(Default)]
pub(crate) struct Service(Option<Motion>);

struct Motion {
    command: Movement,
    last: POINT,
    moved: u16,
    updated: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    Complete,
    Boundary,
    ManualInput,
}

impl Service {
    pub(crate) fn active(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn start(&mut self, command: Movement, now: Instant) -> io::Result<()> {
        let _dpi = crate::screen_capture::Dpi::per_monitor()?;
        if buttons_down() {
            return Err(io::Error::other(
                "Отпустите кнопку мыши перед перемещением курсора.",
            ));
        }
        self.0 = Some(Motion {
            command,
            last: position()?,
            moved: 0,
            updated: now,
        });
        Ok(())
    }

    pub(crate) fn cancel(&mut self) -> bool {
        self.0.take().is_some()
    }

    pub(crate) fn poll(&mut self, now: Instant) -> io::Result<Option<End>> {
        let Some(mut motion) = self.0.take() else {
            return Ok(None);
        };
        let pixels = (now.saturating_duration_since(motion.updated).as_millis() * PIXELS_PER_SECOND
            / 1000)
            .min(12) as u16;
        if pixels == 0 || now.saturating_duration_since(motion.updated) < Duration::from_millis(12)
        {
            self.0 = Some(motion);
            return Ok(None);
        }
        let _dpi = crate::screen_capture::Dpi::per_monitor()?;
        if buttons_down() || position()? != motion.last {
            return Ok(Some(End::ManualInput));
        }
        let mut clip = RECT::default();
        unsafe { GetClipCursor(&mut clip) }.map_err(io::Error::other)?;
        let mut next = motion.last;
        let mut end = None;
        for _ in 0..pixels.min(motion.command.pixels - motion.moved) {
            let point = POINT {
                x: next.x.saturating_add(motion.command.direction.0),
                y: next.y.saturating_add(motion.command.direction.1),
            };
            if point.x < clip.left
                || point.x >= clip.right
                || point.y < clip.top
                || point.y >= clip.bottom
                || unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) }.0 == 0
            {
                end = Some(End::Boundary);
                break;
            }
            next = point;
            motion.moved += 1;
        }
        if next != motion.last {
            unsafe { SetCursorPos(next.x, next.y) }.map_err(io::Error::other)?;
        }
        if end.is_none() && motion.moved == motion.command.pixels {
            end = Some(End::Complete);
        }
        if end.is_none() {
            motion.last = next;
            motion.updated = now;
            self.0 = Some(motion);
        }
        Ok(end)
    }
}

pub(crate) fn position() -> io::Result<POINT> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.map_err(io::Error::other)?;
    Ok(point)
}

fn buttons_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        .any(|button| unsafe { GetAsyncKeyState(i32::from(button.0)) } < 0)
}

#[cfg(test)]
#[test]
fn commands_require_a_direction_and_positive_distance() {
    for phrase in [
        "Перемести курсор вниз на двести двадцать пикселей",
        "Сдвинь курсор вниз на 220 пикселей",
        "Курсор вниз 220!",
    ] {
        assert_eq!(
            parse(phrase).unwrap().unwrap(),
            Movement {
                direction: (0, 1),
                pixels: 220
            }
        );
    }
    for phrase in [
        "Курсор вверх ноль",
        "Курсор влево на -10",
        "Курсор вправо на 4001",
        "Курсор вниз 20 и нажми",
    ] {
        assert!(parse(phrase).unwrap().is_err(), "{phrase}");
    }
    assert!(parse("Не перемещай курсор вниз на 20").is_none());
    assert!(parse("Курсор вправо на 20?").is_none());
    assert!(agrees(
        "Курсор вправо на тысячу",
        "Сдвинь курсор направо на 1000"
    ));
    assert!(!agrees("Курсор вниз 20", "Курсор вниз 200"));
    assert!(!agrees("Курсор вниз -20", "Курсор вниз 20"));
    assert!(!agrees("Курсор вверх 20", "Курсор вниз 20"));
    assert!(wake_retry(
        "Переместить курсор в право на",
        "Курсор вправо 100"
    ));
    assert!(!wake_retry("Курсор влево на", "Курсор вправо 100"));
    assert!(!wake_retry("Курсор вправо на 20", "Курсор вправо 100"));
    assert!(!wake_retry(
        "Не перемести курсор вправо",
        "Курсор вправо 100"
    ));
    assert!(is_stop("Лекс, стоп!"));
    assert!(!is_stop("Не говори стоп"));
}
#[cfg(test)]
#[test]
fn wake_recovery_requires_unambiguous_direction_and_distance() {
    let preview = "примеси курсор в право на две тысячи пикселей";
    let recognized = "перемести крусор вправо на 2000 пикселей.";
    assert_eq!(
        confirm_wake_transcript(preview, recognized).as_deref(),
        Some("перемести курсор вправо на 2000 пикселей."),
    );
    for incompatible in [
        "примеси курсор влево на 2000",
        "примеси курсор вправо на 20",
        "не примеси курсор вправо на 2000",
    ] {
        assert!(confirm_wake_transcript(incompatible, recognized).is_none());
    }
    assert!(parse(preview).is_none());
    assert!(confirmed_wake_command(preview).is_some());
    assert!(confirmed_wake_command("примеси курсор вправо на").is_none());
    assert!(confirmed_wake_command("примеси курсор вправо на -20").is_none());
    assert!(confirmed_wake_command("не примеси курсор вправо на 20").is_none());

    for preview in [
        "",
        "примеси кур сор вправо на сто пикселей",
        "курсор вправо на",
    ] {
        assert_eq!(
            recover_wake_transcript(preview, "Лекс, перемести курсор вправо на 100!").as_deref(),
            Some("перемести курсор вправо на 100!"),
        );
    }
    for preview in [
        "не перемести курсор вправо 100",
        "курсор влево на",
        "курсор вправо на 20",
        "курсор вправо на 20 единиц",
        "цитата «курсор вправо на сто»",
    ] {
        assert!(
            recover_wake_transcript(preview, "Лекс, перемести курсор вправо на 100!").is_none()
        );
    }
    assert!(recover_wake_transcript("", "Перемести курсор вправо 100").is_none());
    assert!(recover_same_utterance(
        "примеси курс о вправо сто",
        "Перевести курсор вправо на сто пикселей.",
        "перемести курсор вправо 100 пикселей.",
    )
    .is_some());
    assert!(
        recover_same_utterance("курсор влево 100", "курсор вправо 100", "курсор вправо 100")
            .is_none()
    );
    assert!(recover_same_utterance("не надо", "курсор вправо 100", "курсор вправо 100").is_none());
    assert!(
        recover_same_utterance("", "перемести курсор вправо 10", "курсор вправо 100").is_none()
    );
}

#[cfg(test)]
#[test]
fn bounded_retry_requires_an_explicit_pointer_command() {
    assert_eq!(
        recover_russian_crop(
            "перемести курсор влево",
            "Перемеси крусор влево на 100 пикселей."
        )
        .as_deref(),
        Some("перемести курсор влево на 100 пикселей."),
    );
    assert!(recover_russian_crop(
        "курсор вправо на 20",
        "Примеси cursor вправо на 100 пикселей."
    )
    .is_none());
    assert!(
        recover_russian_crop("курсор влево", "Примеси cursor вправо на 100 пикселей.").is_none()
    );
    assert!(
        recover_russian_crop("не двигай курсор", "Примеси cursor вправо на 100 пикселей.")
            .is_none()
    );
    for text in [
        "Перемести курсор вправо",
        "Курсор вниз 60",
        "примеси курсор в право сто",
    ] {
        assert!(wake_cursor_command(text), "{text}");
    }
    for text in [
        "Курсор исчез",
        "Не перемести курсор вправо",
        "Перемести курсор вправо?",
        "Объясни, как переместить курсор",
    ] {
        assert!(!wake_cursor_command(text), "{text}");
    }
}
