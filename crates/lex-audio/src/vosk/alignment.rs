use serde::{Deserialize, Serialize};
use serde_json::Value;

const RATE: usize = 16000;

/// Word interval measured from the beginning of the supplied 16 kHz mono PCM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WordTiming {
    pub start_ms: u32,
    pub end_ms: u32,
}

pub(super) fn valid_request(pcm: &[i16], words: &[String]) -> bool {
    !pcm.is_empty()
        && pcm.len() <= 15 * RATE
        && !words.is_empty()
        && words.len() <= 128
        && words.iter().map(String::len).sum::<usize>() <= 3000
        && words.iter().all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|character| character.is_alphabetic() && !character.is_uppercase())
        })
}

pub(super) fn decode(
    segments: &[Value],
    expected: &[String],
    samples: usize,
) -> Option<Vec<WordTiming>> {
    let duration = samples as f64 / RATE as f64;
    let duration_ms = (samples * 1000 / RATE) as u32;
    let mut timings = Vec::with_capacity(expected.len());
    let mut previous_end = 0.;
    for segment in segments {
        let text = segment.get("text")?.as_str()?;
        let Some(words) = segment.get("result") else {
            if text.is_empty() {
                continue;
            }
            return None;
        };
        let words = words.as_array()?;
        let mut text_words = text.split_whitespace();
        for word in words {
            let recognized = word.get("word")?.as_str()?;
            if expected.get(timings.len())?.as_str() != recognized
                || text_words.next()? != recognized
            {
                return None;
            }
            let start = word.get("start")?.as_f64()?;
            let end = word.get("end")?.as_f64()?;
            let confidence = word.get("conf")?.as_f64()?;
            if !start.is_finite()
                || !end.is_finite()
                || !confidence.is_finite()
                || !(0.85..=1.).contains(&confidence)
                || start < previous_end
                || start >= end
                || end > duration
            {
                return None;
            }
            let timing = WordTiming {
                start_ms: (start * 1000.).round() as u32,
                end_ms: (end * 1000.).round() as u32,
            };
            if timing.start_ms >= timing.end_ms || timing.end_ms > duration_ms {
                return None;
            }
            timings.push(timing);
            previous_end = end;
        }
        if text_words.next().is_some() {
            return None;
        }
    }
    (timings.len() == expected.len()).then_some(timings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn segment() -> Value {
        json!({"text":"лекс привет", "result":[
            {"word":"лекс", "start":0.1, "end":0.4, "conf":1.},
            {"word":"привет", "start":0.45, "end":0.8, "conf":0.96}
        ]})
    }

    #[test]
    fn exact_audio_words_preserve_intervals_across_segments() {
        let words = vec!["лекс".into(), "привет".into()];
        let first = json!({"text":"лекс", "result":[
            {"word":"лекс", "start":0.1, "end":0.4, "conf":1.}
        ]});
        let second = json!({"text":"привет", "result":[
            {"word":"привет", "start":0.45, "end":0.8, "conf":0.96}
        ]});
        assert_eq!(
            decode(&[first, second, json!({"text":""})], &words, RATE),
            Some(vec![
                WordTiming {
                    start_ms: 100,
                    end_ms: 400
                },
                WordTiming {
                    start_ms: 450,
                    end_ms: 800
                }
            ])
        );
    }

    #[test]
    fn uncertain_or_malformed_words_fall_back() {
        let expected = vec!["лекс".into(), "привет".into()];
        for (field, value) in [
            ("word", json!("[unk]")),
            ("conf", json!(0.84)),
            ("conf", json!(1.01)),
            ("start", json!(-0.1)),
            ("start", json!(0.39)),
            ("start", json!(0.81)),
            ("end", json!(0.4)),
            ("end", json!(1.01)),
            ("end", Value::Null),
        ] {
            let mut payload = segment();
            payload["result"][1][field] = value;
            assert!(decode(&[payload], &expected, RATE).is_none(), "{field}");
        }
        assert!(decode(&[segment()], &expected[..1], RATE).is_none());
        let mut payload = segment();
        payload["text"] = json!("лекс другая фраза");
        assert!(decode(&[payload], &expected, RATE).is_none());
        assert!(decode(&[json!({"text":"лекс привет"})], &expected, RATE).is_none());
    }

    #[test]
    fn request_bounds_and_unsupported_tokens_do_not_start_alignment() {
        assert!(valid_request(&[0], &["лекс".into()]));
        assert!(!valid_request(&[], &["лекс".into()]));
        assert!(!valid_request(&vec![0; 15 * RATE + 1], &["лекс".into()]));
        for word in ["", "25", "Лекс", "два слова", "[unk]", "лекс\0"] {
            assert!(!valid_request(&[0], &[word.into()]));
        }
        assert!(!valid_request(&[0], &vec!["лекс".into(); 129]));
    }
}
