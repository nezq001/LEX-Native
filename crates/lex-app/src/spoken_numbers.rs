//! Shared Russian number parsing for speech presentation and folder aliases.
pub(crate) fn parse(text: &str, allow_ordinal: bool) -> Option<u16> {
    let thousands = [
        ("тысяча", 1000),
        ("одна тысяча", 1000),
        ("две тысячи", 2000),
        ("три тысячи", 3000),
        ("четыре тысячи", 4000),
        ("пять тысяч", 5000),
        ("шесть тысяч", 6000),
        ("семь тысяч", 7000),
        ("восемь тысяч", 8000),
        ("девять тысяч", 9000),
    ];
    let (thousands, rest) = numeric_prefix(text, &thousands);
    let hundreds = [
        ("сто", 100),
        ("двести", 200),
        ("триста", 300),
        ("четыреста", 400),
        ("пятьсот", 500),
        ("шестьсот", 600),
        ("семьсот", 700),
        ("восемьсот", 800),
        ("девятьсот", 900),
    ];
    let (hundreds, rest) = numeric_prefix(rest, &hundreds);
    let remainder = if rest.is_empty() {
        0
    } else {
        let (prefix, last) = rest.rsplit_once(' ').unwrap_or(("", rest));
        let cardinal = match (allow_ordinal, last) {
            (_, "одна" | "одно") => Some("один"),
            (_, "две") => Some("два"),
            (true, "первый" | "первого") => Some("один"),
            (true, "второй" | "второго") => Some("два"),
            (true, "третий" | "третьего") => Some("три"),
            (true, "четвертый" | "четвёртый" | "четвертого" | "четвёртого") => {
                Some("четыре")
            }
            (true, "пятый" | "пятого") => Some("пять"),
            (true, "шестой" | "шестого") => Some("шесть"),
            (true, "седьмой" | "седьмого") => Some("семь"),
            (true, "восьмой" | "восьмого") => Some("восемь"),
            (true, "девятый" | "девятого") => Some("девять"),
            _ => None,
        };
        let value = if let Some(cardinal) = cardinal {
            crate::system_intents::number(format!("{prefix} {cardinal}").trim_start())?
        } else {
            crate::system_intents::number(rest)?
        };
        if value >= 100 {
            return None;
        }
        value
    };
    Some(thousands + hundreds + remainder)
}

fn numeric_prefix<'a>(text: &'a str, prefixes: &[(&str, u16)]) -> (u16, &'a str) {
    prefixes
        .iter()
        .find_map(|(prefix, value)| {
            let rest = text.strip_prefix(prefix)?;
            if rest.is_empty() {
                Some((*value, rest))
            } else {
                rest.strip_prefix(' ').map(|rest| (*value, rest))
            }
        })
        .unwrap_or((0, text))
}

/// Formats Russian whole numbers in the displayed dictation, preserving the
/// surrounding text and punctuation. The underlying ASR text stays untouched.
pub(crate) fn for_dictation(text: &str) -> String {
    let words: Vec<_> = text
        .split_inclusive(|ch: char| !ch.is_alphanumeric())
        .scan(0, |offset, segment| {
            let start = *offset;
            *offset += segment.len();
            let word = segment.trim_end_matches(|ch: char| !ch.is_alphanumeric());
            Some((start, start + word.len()))
        })
        .filter(|(start, end)| start < end)
        .collect();

    let mut output = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < words.len() {
        let (start, mut end) = words[index];
        if parse(&text[start..end].to_lowercase(), true).is_none() {
            index += 1;
            continue;
        }
        let mut candidate = None;
        // Up to six words cover a four-digit Russian cardinal.
        for (next, &(word_start, word_end)) in words.iter().enumerate().skip(index).take(6) {
            if (next != index && !text[end..word_start].chars().all(char::is_whitespace))
                || !text[word_start..word_end]
                    .chars()
                    .all(|ch| matches!(ch, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё'))
            {
                break;
            }
            end = word_end;
            let normalized = text[start..end]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            if let Some(number) = parse(&normalized, false) {
                candidate = Some((next + 1, end, Some(number)));
            } else if parse(&normalized, true).is_some() {
                // Leave the full ordinal intact, rather than rewriting only its prefix.
                candidate = Some((next + 1, end, None));
            }
        }
        if let Some((next, end, value)) = candidate {
            let followed_by_fraction = words.get(next).is_some_and(|&(next_start, next_end)| {
                text[end..next_start].chars().all(char::is_whitespace)
                    && matches!(
                        text[next_start..next_end].to_lowercase().as_str(),
                        "целая"
                            | "целых"
                            | "десятая"
                            | "десятых"
                            | "сотая"
                            | "сотых"
                            | "тысячная"
                            | "тысячных"
                    )
            });
            if let Some(value) = value.filter(|_| !followed_by_fraction) {
                output.push_str(&text[copied..start]);
                output.push_str(&value.to_string());
                copied = end;
            }
            index = next;
        } else {
            index += 1;
        }
    }
    output.push_str(&text[copied..]);
    output
}

#[cfg(test)]
mod tests {
    use super::for_dictation;

    #[test]
    fn rewrites_whole_numbers_and_preserves_the_rest_of_dictation() {
        assert_eq!(
            for_dictation("Архив две тысячи двадцать шесть, две папки и сто пять файлов."),
            "Архив 2026, 2 папки и 105 файлов."
        );
        assert_eq!(
            for_dictation("Версии 2025 и две тысячи двадцать шесть."),
            "Версии 2025 и 2026."
        );
        assert_eq!(for_dictation("Двадцать, пять."), "20, 5.");
        assert_eq!(for_dictation("Двадцать две папки."), "22 папки.");
        assert_eq!(for_dictation("Год две тысячи двадцать"), "Год 2020");
        assert_eq!(for_dictation("Год две тысячи двадцать шесть"), "Год 2026");
    }

    #[test]
    fn leaves_ordinals_and_spoken_fractions_intact() {
        let text = "Две тысячи двадцать шестой. Две целых пять десятых.";
        assert_eq!(for_dictation(text), text);
    }
}
