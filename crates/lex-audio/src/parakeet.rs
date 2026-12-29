//! sherpa-onnx 1.12.23 C API. Keep the ABI in sync with the bundled DLL.
use std::{
    ffi::{c_char, c_void, CStr, CString},
    io,
    path::Path,
    ptr::NonNull,
};

use crate::vosk::Library;

type Ptr = *mut c_void;
type Create = unsafe extern "C" fn(*const Config) -> Ptr;
type Unary = unsafe extern "C" fn(Ptr);
type Stream = unsafe extern "C" fn(Ptr) -> Ptr;
type Accept = unsafe extern "C" fn(Ptr, i32, *const f32, i32);
type Decode = unsafe extern "C" fn(Ptr, Ptr);
type ResultJson = unsafe extern "C" fn(Ptr) -> *const c_char;
type FreeJson = unsafe extern "C" fn(*const c_char);

#[repr(C)]
struct Model {
    transducer: [*const c_char; 3],
    paraformer: *const c_char,
    nemo_ctc: *const c_char,
    whisper: Whisper,
    tdnn: *const c_char,
    tokens: *const c_char,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
    model_type: *const c_char,
    modeling_unit: *const c_char,
    bpe_vocab: *const c_char,
    telespeech_ctc: *const c_char,
    sense_voice: SenseVoice,
    moonshine: [*const c_char; 4],
    fire_red: [*const c_char; 2],
    dolphin: *const c_char,
    zipformer: *const c_char,
    canary: Canary,
    wenet: *const c_char,
    omnilingual: *const c_char,
    medasr: *const c_char,
    funasr: FunAsr,
}

#[repr(C)]
struct Whisper {
    paths: [*const c_char; 4],
    tail_paddings: i32,
}
#[repr(C)]
struct SenseVoice {
    model: *const c_char,
    language: *const c_char,
    use_itn: i32,
}
#[repr(C)]
struct Canary {
    paths: [*const c_char; 4],
    use_pnc: i32,
}
#[repr(C)]
struct FunAsr {
    options: [*const c_char; 6],
    max_new_tokens: i32,
    temperature: f32,
    top_p: f32,
    seed: i32,
}
#[repr(C)]
struct Lm {
    model: *const c_char,
    scale: f32,
}
#[repr(C)]
struct Config {
    sample_rate: i32,
    feature_dim: i32,
    model: Model,
    lm: Lm,
    decoding_method: *const c_char,
    max_active_paths: i32,
    hotwords_file: *const c_char,
    hotwords_score: f32,
    rule_fsts: *const c_char,
    rule_fars: *const c_char,
    blank_penalty: f32,
    hr: [*const c_char; 3],
}

struct Recognizer {
    _dll: Library,
    handle: NonNull<c_void>,
    destroy: Unary,
    stream: Stream,
    destroy_stream: Unary,
    accept: Accept,
    decode: Decode,
    result: ResultJson,
    free_json: FreeJson,
}

impl Recognizer {
    fn open(runtime: &Path, assets: &Path) -> io::Result<Self> {
        let dll = Library::open(
            &runtime
                .join("parakeet/sherpa-onnx-c-api.dll")
                .canonicalize()?,
        )?;
        macro_rules! entry {
            ($name:literal, $ty:ty) => {
                std::mem::transmute::<unsafe extern "system" fn(), $ty>(dll.symbol($name)?)
            };
        }
        let root = assets.join("models/parakeet-native");
        let paths = [
            "encoder.int8.onnx",
            "decoder.int8.onnx",
            "joiner.int8.onnx",
            "tokens.txt",
        ]
        .map(|name| root.join(name));
        if paths.iter().any(|path| !path.is_file()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "Parakeet assets"));
        }
        let paths = paths
            .iter()
            .map(|path| {
                let native = crate::asr::ascii_path(path)?;
                CString::new(native.to_string_lossy().as_bytes()).map_err(io::Error::other)
            })
            .collect::<io::Result<Vec<_>>>()?;
        // All fields are C pointers or scalars. The version guard precedes the call with the ABI struct.
        unsafe {
            let get_version = entry!(
                c"SherpaOnnxGetVersionStr",
                unsafe extern "C" fn() -> *const c_char
            );
            if CStr::from_ptr(get_version()).to_bytes() != b"1.12.23" {
                return Err(io::Error::other("Unsupported sherpa-onnx DLL version"));
            }
            let mut config: Config = std::mem::zeroed();
            config.sample_rate = 16_000;
            config.feature_dim = 80;
            config.model.transducer = [paths[0].as_ptr(), paths[1].as_ptr(), paths[2].as_ptr()];
            config.model.tokens = paths[3].as_ptr();
            config.model.num_threads = 4;
            config.model.provider = c"cpu".as_ptr();
            config.model.model_type = c"nemo_transducer".as_ptr();
            config.decoding_method = c"greedy_search".as_ptr();
            config.max_active_paths = 4;
            let create = entry!(c"SherpaOnnxCreateOfflineRecognizer", Create);
            let destroy = entry!(c"SherpaOnnxDestroyOfflineRecognizer", Unary);
            let stream = entry!(c"SherpaOnnxCreateOfflineStream", Stream);
            let destroy_stream = entry!(c"SherpaOnnxDestroyOfflineStream", Unary);
            let accept = entry!(c"SherpaOnnxAcceptWaveformOffline", Accept);
            let decode = entry!(c"SherpaOnnxDecodeOfflineStream", Decode);
            let result = entry!(c"SherpaOnnxGetOfflineStreamResultAsJson", ResultJson);
            let free_json = entry!(c"SherpaOnnxDestroyOfflineStreamResultJson", FreeJson);
            let handle = NonNull::new(create(&config))
                .ok_or_else(|| io::Error::other("Parakeet recognizer initialization failed"))?;
            Ok(Self {
                _dll: dll,
                handle,
                destroy,
                stream,
                destroy_stream,
                accept,
                decode,
                result,
                free_json,
            })
        }
    }

    fn recognize(&self, pcm: &[i16]) -> io::Result<String> {
        let samples = pcm
            .iter()
            .map(|&sample| f32::from(sample) / 32768.)
            .collect::<Vec<_>>();
        let count = i32::try_from(samples.len()).map_err(io::Error::other)?;
        // The recognizer and its streams are confined to the audio worker thread.
        unsafe {
            let stream = (self.stream)(self.handle.as_ptr());
            if stream.is_null() {
                return Err(io::Error::other("Parakeet stream initialization failed"));
            }
            (self.accept)(stream, 16_000, samples.as_ptr(), count);
            (self.decode)(self.handle.as_ptr(), stream);
            let json = (self.result)(stream);
            let text = if json.is_null() {
                Err(io::Error::other("Parakeet returned no text"))
            } else {
                let text =
                    serde_json::from_slice::<serde_json::Value>(CStr::from_ptr(json).to_bytes())
                        .map_err(io::Error::other)
                        .map(|record| {
                            record["text"]
                                .as_str()
                                .unwrap_or_default()
                                .trim()
                                .to_owned()
                        });
                (self.free_json)(json);
                text
            };
            (self.destroy_stream)(stream);
            text
        }
    }
}
impl Drop for Recognizer {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.handle.as_ptr()) }
    }
}

pub(crate) mod process;
pub use process::{run_worker, Worker};
