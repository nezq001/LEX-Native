use crate::AudioResult;
use std::{
    ffi::{c_char, c_int, c_void, CStr, CString, OsString},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::NonNull,
};

type Ptr = *mut c_void;
type ResultFn = unsafe extern "C" fn(Ptr) -> *const c_char;

pub(crate) struct Library(NonNull<c_void>);

impl Library {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: path is terminated and stays valid during the call.
        let handle =
            unsafe { LoadLibraryExW(path.as_ptr(), std::ptr::null_mut(), 0x00000100 | 0x00001000) };
        NonNull::new(handle)
            .map(Self)
            .ok_or_else(io::Error::last_os_error)
    }

    pub(crate) fn symbol(&self, name: &CStr) -> io::Result<unsafe extern "system" fn()> {
        // SAFETY: the module handle is live and name is NUL terminated.
        unsafe { GetProcAddress(self.0.as_ptr(), name.as_ptr()) }
            .ok_or_else(io::Error::last_os_error)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: Library uniquely owns this reference to the module.
        unsafe { FreeLibrary(self.0.as_ptr()) };
    }
}

struct Api {
    _library: Library,
    new_model: unsafe extern "C" fn(*const c_char) -> Ptr,
    free_model: unsafe extern "C" fn(Ptr),
    new_decoder: unsafe extern "C" fn(Ptr, f32) -> Ptr,
    free_decoder: unsafe extern "C" fn(Ptr),
    accept: unsafe extern "C" fn(Ptr, *const i16, c_int) -> c_int,
    partial: ResultFn,
    result: ResultFn,
    final_result: ResultFn,
    reset: unsafe extern "C" fn(Ptr),
}

pub struct Vosk {
    model: NonNull<c_void>,
    api: Api,
    alignment_grammar: bool,
}

impl Vosk {
    pub fn open(dll: &Path, model: &Path) -> AudioResult<Self> {
        if !model.join("am/final.mdl").is_file() {
            return Err(
                io::Error::new(io::ErrorKind::NotFound, "Vosk acoustic model is missing").into(),
            );
        }
        let dll = dll.canonicalize()?;
        let alignment_grammar =
            model.join("graph/HCLr.fst").is_file() && model.join("graph/Gr.fst").is_file();
        // The caller selects a trusted native DLL. Restrict dependent DLL search
        // to that directory and the default trusted Windows locations.
        let library = Library::open(&dll)?;
        macro_rules! entry {
            ($name:literal, $signature:ty) => {
                std::mem::transmute::<unsafe extern "system" fn(), $signature>(
                    library.symbol($name)?,
                )
            };
        }
        // SAFETY: Vosk exports these exact function signatures.
        unsafe {
            let quiet: unsafe extern "C" fn(c_int) =
                entry!(c"vosk_set_log_level", unsafe extern "C" fn(c_int));
            quiet(-1);
            let api = Api {
                new_model: entry!(
                    c"vosk_model_new",
                    unsafe extern "C" fn(*const c_char) -> Ptr
                ),
                free_model: entry!(c"vosk_model_free", unsafe extern "C" fn(Ptr)),
                new_decoder: entry!(
                    c"vosk_recognizer_new",
                    unsafe extern "C" fn(Ptr, f32) -> Ptr
                ),
                free_decoder: entry!(c"vosk_recognizer_free", unsafe extern "C" fn(Ptr)),
                accept: entry!(
                    c"vosk_recognizer_accept_waveform_s",
                    unsafe extern "C" fn(Ptr, *const i16, c_int) -> c_int
                ),
                partial: entry!(c"vosk_recognizer_partial_result", ResultFn),
                result: entry!(c"vosk_recognizer_result", ResultFn),
                final_result: entry!(c"vosk_recognizer_final_result", ResultFn),
                reset: entry!(c"vosk_recognizer_reset", unsafe extern "C" fn(Ptr)),
                _library: library,
            };
            let path = narrow_engine_path(model)?;
            let path = CString::new(
                path.to_str()
                    .ok_or_else(|| io::Error::other("invalid model path"))?,
            )?;
            let model = NonNull::new((api.new_model)(path.as_ptr()))
                .ok_or_else(|| io::Error::other("Vosk could not load the model"))?;
            Ok(Self {
                model,
                api,
                alignment_grammar,
            })
        }
    }

    pub(crate) fn decoder(&self) -> AudioResult<Decoder<'_>> {
        // SAFETY: Vosk keeps the model live for the recognizer's lifetime.
        let decoder = unsafe { (self.api.new_decoder)(self.model.as_ptr(), 16000.) };
        let decoder =
            NonNull::new(decoder).ok_or_else(|| io::Error::other("Vosk recognizer unavailable"))?;
        Ok(Decoder {
            decoder,
            api: &self.api,
        })
    }
    pub(crate) fn wake_decoder(&self) -> AudioResult<Decoder<'_>> {
        self.wake_grammar(r#"["лекс", "[unk]", "алексей", "алекс"]"#)
    }

    pub(crate) fn confusable_wake(&self, pcm: &[i16], after_ms: u64) -> AudioResult<bool> {
        let mut decoder = self.wake_grammar(
            r#"["лекс", "[unk]", "алексей", "алекс", "лет", "лец", "лексика", "лекция", "лекции"]"#,
        )?;
        decoder.accept(pcm)?;
        let result = decoder.read_json(decoder.api.final_result)?;
        Ok(confusable_name(&result, after_ms))
    }

    pub(crate) fn align_words(
        &self,
        pcm: &[i16],
        words: &[String],
    ) -> AudioResult<Option<Vec<super::WordTiming>>> {
        if !self.alignment_grammar || !super::alignment::valid_request(pcm, words) {
            return Ok(None);
        }
        for word in words {
            if !self.contains_word(word)? {
                return Ok(None);
            }
        }
        let grammar = serde_json::to_string(&[words.join(" "), "[unk]".into()])?;
        let mut decoder = self.grammar_decoder(&grammar)?;
        let mut segments = Vec::new();
        for chunk in pcm.chunks(4000) {
            if decoder.accept(chunk)? {
                segments.push(decoder.read_json(decoder.api.result)?);
            }
        }
        segments.push(decoder.read_json(decoder.api.final_result)?);
        Ok(super::alignment::decode(&segments, words, pcm.len()))
    }

    fn contains_word(&self, word: &str) -> AudioResult<bool> {
        let word = CString::new(word)?;
        // SAFETY: the C API borrows a live model and the terminated word for this call.
        unsafe {
            let find = std::mem::transmute::<
                unsafe extern "system" fn(),
                unsafe extern "C" fn(Ptr, *const c_char) -> c_int,
            >(self.api._library.symbol(c"vosk_model_find_word")?);
            Ok(find(self.model.as_ptr(), word.as_ptr()) >= 0)
        }
    }

    fn wake_grammar(&self, grammar: &str) -> AudioResult<Decoder<'_>> {
        if !self.contains_word("лекс")? {
            return Err(io::Error::other("Vosk vocabulary has no entry for «лекс»").into());
        }
        self.grammar_decoder(grammar)
    }

    fn grammar_decoder(&self, grammar: &str) -> AudioResult<Decoder<'_>> {
        // SAFETY: these are the C API signatures and the decoder borrows the model.
        unsafe {
            let new = std::mem::transmute::<
                unsafe extern "system" fn(),
                unsafe extern "C" fn(Ptr, f32, *const c_char) -> Ptr,
            >(self.api._library.symbol(c"vosk_recognizer_new_grm")?);
            let grammar = CString::new(grammar)?;
            let words = std::mem::transmute::<
                unsafe extern "system" fn(),
                unsafe extern "C" fn(Ptr, c_int),
            >(self.api._library.symbol(c"vosk_recognizer_set_words")?);
            let partial_words = std::mem::transmute::<
                unsafe extern "system" fn(),
                unsafe extern "C" fn(Ptr, c_int),
            >(
                self.api
                    ._library
                    .symbol(c"vosk_recognizer_set_partial_words")?,
            );
            let decoder = NonNull::new(new(self.model.as_ptr(), 16000., grammar.as_ptr()))
                .ok_or_else(|| io::Error::other("Vosk grammar recognizer unavailable"))?;
            words(decoder.as_ptr(), 1);
            partial_words(decoder.as_ptr(), 1);
            Ok(Decoder {
                decoder,
                api: &self.api,
            })
        }
    }
}

impl Drop for Vosk {
    fn drop(&mut self) {
        // SAFETY: all decoders borrow self, and the model and library are live.
        unsafe { (self.api.free_model)(self.model.as_ptr()) };
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Recognition {
    pub text: String,
    pub wake_end_ms: Option<u64>,
}

fn confusable_name(result: &serde_json::Value, after_ms: u64) -> bool {
    let Some(words) = result["result"].as_array().filter(|words| words.len() == 1) else {
        return false;
    };
    let word = &words[0];
    // A match on just the prefix must not veto a command that follows it.
    if after_ms > 0
        && word["end"]
            .as_f64()
            .is_none_or(|end| (end * 1000.).round() <= after_ms as f64)
    {
        return false;
    }
    matches!(
        word["word"].as_str(),
        Some("лет" | "лец" | "алекс" | "алексей" | "лексика" | "лекция" | "лекции")
    ) && word["conf"]
        .as_f64()
        .is_some_and(|confidence| confidence >= 0.90)
}

fn decode_result(result: &serde_json::Value, key: &str, timing: &str) -> Recognition {
    let Some(text) = result.get(key).and_then(serde_json::Value::as_str) else {
        // At a decoder boundary Vosk can return an empty object or the other
        // result shape. Treat it as no result for the requested phase.
        return Recognition {
            text: String::new(),
            wake_end_ms: None,
        };
    };
    let wake_end_ms = result[timing].get(0).and_then(|first| {
        let start = first["start"].as_f64()?;
        let end = first["end"].as_f64()?;
        let confidence = first["conf"].as_f64()?;
        (!text.is_empty()
            && first["word"].as_str() == Some("лекс")
            && confidence >= 0.75
            && end - start >= 0.15)
            .then_some((end * 1000.0).round() as u64)
    });
    Recognition {
        text: text.into(),
        wake_end_ms,
    }
}

pub(crate) struct Decoder<'a> {
    decoder: NonNull<c_void>,
    api: &'a Api,
}

impl Decoder<'_> {
    pub(crate) fn accept(&mut self, pcm: &[i16]) -> AudioResult<bool> {
        // SAFETY: PCM stays valid during this call. The C API uses sample count.
        let accepted = unsafe {
            (self.api.accept)(self.decoder.as_ptr(), pcm.as_ptr(), pcm.len().try_into()?)
        };
        match accepted {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(io::Error::other("Vosk rejected audio").into()),
        }
    }

    fn read_json(&mut self, method: ResultFn) -> AudioResult<serde_json::Value> {
        // SAFETY: Vosk returns a NUL-terminated string valid until its next call.
        let result = unsafe { method(self.decoder.as_ptr()) };
        if result.is_null() {
            return Err(io::Error::other("Vosk returned no result").into());
        }
        Ok(serde_json::from_slice(
            unsafe { CStr::from_ptr(result) }.to_bytes(),
        )?)
    }

    fn read(&mut self, method: ResultFn, key: &str, timing: &str) -> AudioResult<Recognition> {
        Ok(decode_result(&self.read_json(method)?, key, timing))
    }

    pub(crate) fn partial(&mut self) -> AudioResult<Recognition> {
        self.read(self.api.partial, "partial", "partial_result")
    }

    pub(crate) fn result(&mut self) -> AudioResult<Recognition> {
        self.read(self.api.result, "text", "result")
    }

    pub(crate) fn finish(&mut self) -> AudioResult<Recognition> {
        self.read(self.api.final_result, "text", "result")
    }

    pub(crate) fn reset(&mut self) {
        // SAFETY: the recognizer remains live and is used by one thread.
        unsafe { (self.api.reset)(self.decoder.as_ptr()) };
    }
}

impl Drop for Decoder<'_> {
    fn drop(&mut self) {
        // SAFETY: this is the unique recognizer owner.
        unsafe { (self.api.free_decoder)(self.decoder.as_ptr()) };
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryExW(path: *const u16, file: Ptr, flags: u32) -> Ptr;
    fn GetProcAddress(module: Ptr, name: *const c_char) -> Option<unsafe extern "system" fn()>;
    fn FreeLibrary(module: Ptr) -> i32;
    fn GetShortPathNameW(path: *const u16, short: *mut u16, capacity: u32) -> u32;
}

pub(crate) fn narrow_engine_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    if absolute.to_str().is_some_and(str::is_ascii) {
        return Ok(absolute);
    }
    let wide: Vec<u16> = absolute.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = vec![0; 32768];
    // SAFETY: the input is NUL terminated and the output length is in UTF-16 units.
    let count =
        unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if count == 0 || count as usize >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    let short = PathBuf::from(OsString::from_wide(&buffer[..count as usize]));
    if !short.to_str().is_some_and(str::is_ascii) {
        return Err(io::Error::other(
            "this speech engine needs an ASCII path or Windows short names",
        ));
    }
    Ok(short)
}

#[cfg(test)]
mod tests {
    use super::decode_result;

    #[test]
    fn competing_word_must_cover_the_continuation() {
        let prefix = json!({"result":[{"word":"лец","conf":1.,"end":0.54}]});
        assert!(!super::confusable_name(&prefix, 540));
        assert!(!super::confusable_name(&prefix, 760));
        let whole = json!({"result":[{"word":"лексика","conf":1.,"end":0.96}]});
        assert!(super::confusable_name(&whole, 760));
        let missing = json!({"result":[{"word":"лец","conf":1.}]});
        assert!(!super::confusable_name(&missing, 760));
    }

    #[test]
    fn veto_requires_one_confident_competing_word() {
        let confusable_name = |result: &serde_json::Value| super::confusable_name(result, 0);
        let heard = |word: &str, conf: f64| {
            serde_json::json!({
                "result": [{"word":word,"conf":conf}]
            })
        };
        assert!(confusable_name(&heard("лец", 1.)));
        assert!(confusable_name(&heard("лет", 0.91)));
        for word in ["лексика", "лекция", "лекции"] {
            assert!(confusable_name(&heard(word, 0.90)));
            assert!(!confusable_name(&heard(word, 0.89)));
        }
        assert!(!confusable_name(&heard("лец", 0.63)));
        assert!(!confusable_name(&heard("лекс", 1.)));
        assert!(!confusable_name(&heard("[unk]", 1.)));
        assert!(!confusable_name(&serde_json::json!({"result": [
            {"word":"алекс","conf":1.}, {"word":"скажи","conf":1.}
        ]})));
    }
    use serde_json::json;

    #[test]
    fn missing_phase_text_never_confirms_wake() {
        for payload in [
            json!({}),
            json!({"partial": null}),
            json!({"text": ""}),
            json!({"text": "лекс", "partial_result": [
                {"word": "лекс", "start": 0.1, "end": 0.5, "conf": 1.0}
            ]}),
        ] {
            let result = decode_result(&payload, "partial", "partial_result");
            assert!(result.text.is_empty());
            assert_eq!(result.wake_end_ms, None);
        }
    }
}
