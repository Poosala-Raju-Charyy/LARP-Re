//! Windows speech synthesis for the title's native accessibility narration.
//!
//! The title owns playback: this module synthesizes a WAVE stream in memory
//! and returns it through the existing XGameRuntime stream callbacks. Each
//! synthesizer and stream has an independent opaque handle. Synthesis runs on
//! a worker thread; stream_size waits for the completed data before playback.
//! If Windows speech is unavailable, the stream remains valid silence.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
#[cfg(windows)]
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
#[cfg(windows)]
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, text,
};

pub const PROVIDER: Guid = Guid::new(
    0x3e24_1977,
    0x6237,
    0x41e9,
    [0x85, 0x59, 0x10, 0x2c, 0x2d, 0x99, 0x83, 0xf1],
);
pub const IID: Guid = Guid::new(
    0xd722_b373,
    0x8c4d,
    0x4692,
    [0x9e, 0x51, 0xd6, 0xad, 0x9b, 0x37, 0xaa, 0x7d],
);

pub static OBJECT: Object = Object::new("accessibility", &VTABLE);
pub const INTERFACES: &[Interface] = &[(PROVIDER, IID, &OBJECT)];

const SILENCE: [u8; 44] =
    *b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\0\0\0\0";
#[cfg(any(windows, test))]
const TARGET_RATE: u32 = 16_000;
const MAX_TEXT_BYTES: usize = 64 * 1024;
#[cfg(any(windows, test))]
const MAX_AUDIO_BYTES: usize = 8 * 1024 * 1024;
const MAX_ACTIVE_SYNTHESIS: usize = 4;

type This = *const Object;
type Handle = usize;

#[cfg(any(windows, test))]
#[repr(C)]
struct VoiceInfo {
    description: *const c_char,
    display_name: *const c_char,
    /// XSpeechSynthesizerVoiceGender: 0 = Female, 1 = Male.
    gender: u32,
    voice_id: *const c_char,
    language: *const c_char,
}

#[cfg(all(target_pointer_width = "64", any(windows, test)))]
const _: () = {
    assert!(std::mem::size_of::<VoiceInfo>() == 40);
    assert!(std::mem::offset_of!(VoiceInfo, description) == 0);
    assert!(std::mem::offset_of!(VoiceInfo, display_name) == 8);
    assert!(std::mem::offset_of!(VoiceInfo, gender) == 16);
    assert!(std::mem::offset_of!(VoiceInfo, voice_id) == 24);
    assert!(std::mem::offset_of!(VoiceInfo, language) == 32);
};

#[cfg(windows)]
type VoicesCallback = unsafe extern "system" fn(*const VoiceInfo, *mut c_void) -> u8;

#[cfg(windows)]
use std::ffi::CString;

#[cfg(windows)]
struct WinRtApartment;

#[cfg(windows)]
impl Drop for WinRtApartment {
    fn drop(&mut self) {
        // SAFETY: this guard is created only after successful RoInitialize.
        unsafe { windows::Win32::System::WinRT::RoUninitialize() };
    }
}

#[cfg(windows)]
fn voice_c_string(value: String) -> Result<CString, String> {
    CString::new(value.replace('\0', ""))
        .map_err(|_| "voice metadata contains an invalid NUL byte".to_owned())
}

struct HandleToken {
    id: usize,
}

struct SynthesizerEntry {
    _token: Box<HandleToken>,
    state: Synthesizer,
}

struct StreamEntry {
    _token: Box<HandleToken>,
    stream: Arc<Stream>,
}

static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(1);
static ACTIVE_SYNTHESIS: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct Synthesizer {
    voice_id: Option<String>,
}

struct Stream {
    data: Mutex<Option<Vec<u8>>>,
    ready: Condvar,
}

impl Stream {
    fn pending() -> Self {
        Self {
            data: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn complete(&self, bytes: Vec<u8>) {
        let mut data = self.data.lock().unwrap_or_else(|error| error.into_inner());
        if data.is_none() {
            *data = Some(bytes);
        }
        self.ready.notify_all();
    }

    fn with_data<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let mut data = self.data.lock().unwrap_or_else(|error| error.into_inner());
        let deadline = Instant::now() + Duration::from_secs(10);
        while data.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!("speech: synthesis timed out; returning silence");
                *data = Some(SILENCE.to_vec());
                self.ready.notify_all();
                break;
            }
            let (next, timeout) = self
                .ready
                .wait_timeout(data, remaining)
                .unwrap_or_else(|error| error.into_inner());
            data = next;
            if timeout.timed_out() && data.is_none() {
                tracing::warn!("speech: synthesis timed out; returning silence");
                *data = Some(SILENCE.to_vec());
                self.ready.notify_all();
                break;
            }
        }
        f(data.as_deref().expect("completed stream has data"))
    }
}

fn synthesizers() -> &'static Mutex<HashMap<Handle, SynthesizerEntry>> {
    static TABLE: OnceLock<Mutex<HashMap<Handle, SynthesizerEntry>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn streams() -> &'static Mutex<HashMap<Handle, StreamEntry>> {
    static TABLE: OnceLock<Mutex<HashMap<Handle, StreamEntry>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_token() -> Box<HandleToken> {
    loop {
        let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return Box::new(HandleToken { id });
        }
    }
}

fn invalid_handle() -> HRESULT {
    super::xasync::E_INVALIDARG
}

extern "system" fn enumerate_voices(
    _: This,
    context: *mut c_void,
    callback: *const c_void,
) -> HRESULT {
    if callback.is_null() {
        return invalid_handle();
    }
    #[cfg(windows)]
    {
        // The GDK callback is BOOLEAN __stdcall (const VoiceInformation*, void*).
        // SAFETY: the title supplies the documented callback pointer.
        let callback: VoicesCallback = unsafe { std::mem::transmute(callback) };
        return match enumerate_voices_winrt(context, callback) {
            Ok(()) => S_OK,
            Err(error) => {
                tracing::warn!(%error, "speech: voice enumeration failed");
                0x8000_4005u32 as i32
            }
        };
    }
    #[cfg(not(windows))]
    {
        let _ = context;
        S_OK
    }
}

#[cfg(windows)]
fn enumerate_voices_winrt(
    context: *mut c_void,
    callback: VoicesCallback,
) -> Result<(), String> {
    use windows::Media::SpeechSynthesis::{SpeechSynthesizer, VoiceGender};
    use windows::Win32::System::WinRT::{RO_INIT_TYPE, RoInitialize};

    // The title may call enumeration from either an STA or MTA thread. First
    // try MTA, then reuse/create an STA if the caller already chose that model.
    unsafe { RoInitialize(RO_INIT_TYPE(1)) }
        .or_else(|_| unsafe { RoInitialize(RO_INIT_TYPE(0)) })
        .map_err(|error| format!("WinRT init: {error}"))?;
    let _apartment = WinRtApartment;

    let voices = SpeechSynthesizer::AllVoices()
        .map_err(|error| format!("enumerate installed voices: {error}"))?;
    let count = voices
        .Size()
        .map_err(|error| format!("voice count: {error}"))?;
    for index in 0..count {
        let voice = voices
            .GetAt(index)
            .map_err(|error| format!("get voice {index}: {error}"))?;
        let description = voice_c_string(
            voice
                .Description()
                .map_err(|error| format!("voice description: {error}"))?
                .to_string(),
        )?;
        let display_name = voice_c_string(
            voice
                .DisplayName()
                .map_err(|error| format!("voice display name: {error}"))?
                .to_string(),
        )?;
        let voice_id = voice_c_string(
            voice
                .Id()
                .map_err(|error| format!("voice id: {error}"))?
                .to_string(),
        )?;
        let language = voice_c_string(
            voice
                .Language()
                .map_err(|error| format!("voice language: {error}"))?
                .to_string(),
        )?;
        let gender = match voice.Gender().map_err(|error| format!("voice gender: {error}"))? {
            VoiceGender::Female => 0,
            VoiceGender::Male => 1,
            // The GDK ABI has no `Unknown` value; use its female default.
            _ => 0,
        };
        let info = VoiceInfo {
            description: description.as_ptr(),
            display_name: display_name.as_ptr(),
            gender,
            voice_id: voice_id.as_ptr(),
            language: language.as_ptr(),
        };
        if unsafe { callback(&info, context) } == 0 {
            break;
        }
    }
    Ok(())
}

extern "system" fn create(_: This, out: *mut *const u8) -> HRESULT {
    if out.is_null() {
        return invalid_handle();
    }
    let token = next_token();
    let id = token.id;
    let handle = (&*token as *const HandleToken).cast::<u8>();
    synthesizers()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            handle as Handle,
            SynthesizerEntry {
                _token: token,
                state: Synthesizer::default(),
            },
        );
    tracing::debug!(synthesizer_id = id, "speech: synthesizer created");
    put(out, handle)
}

extern "system" fn close(_: This, handle: *const u8) -> HRESULT {
    let handle = handle as Handle;
    synthesizers()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&handle);
    streams()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&handle);
    S_OK
}

extern "system" fn set_default_voice(_: This, handle: *const u8) -> HRESULT {
    let mut table = synthesizers()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(synthesizer) = table.get_mut(&(handle as Handle)) else {
        return invalid_handle();
    };
    synthesizer.state.voice_id = None;
    S_OK
}

extern "system" fn set_custom_voice(
    _: This,
    handle: *const u8,
    voice: *const c_char,
) -> HRESULT {
    let Some(voice) = text(voice) else {
        return invalid_handle();
    };
    if voice.len() > 1024 {
        return invalid_handle();
    }
    let mut table = synthesizers()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(synthesizer) = table.get_mut(&(handle as Handle)) else {
        return invalid_handle();
    };
    let voice = voice.trim();
    synthesizer.state.voice_id = (!voice.is_empty()).then(|| voice.to_owned());
    S_OK
}

fn create_stream(
    synthesizer: *const u8,
    words: *const c_char,
    out: *mut *const u8,
    ssml: bool,
) -> HRESULT {
    if out.is_null() {
        return invalid_handle();
    }
    let Some(words) = text(words) else {
        return invalid_handle();
    };
    if words.len() > MAX_TEXT_BYTES {
        return invalid_handle();
    }
    let voice_id = {
        let table = synthesizers()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(synthesizer) = table.get(&(synthesizer as Handle)) else {
            return invalid_handle();
        };
        synthesizer.state.voice_id.clone()
    };

    let token = next_token();
    let id = token.id;
    let handle = (&*token as *const HandleToken).cast::<u8>();
    let stream = Arc::new(Stream::pending());
    streams()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            handle as Handle,
            StreamEntry {
                _token: token,
                stream: Arc::clone(&stream),
            },
        );

    let text_len = words.len();
    let worker_stream = Arc::clone(&stream);
    let active = ACTIVE_SYNTHESIS.fetch_add(1, Ordering::AcqRel);
    if active >= MAX_ACTIVE_SYNTHESIS {
        ACTIVE_SYNTHESIS.fetch_sub(1, Ordering::AcqRel);
        tracing::warn!(active = active, "speech: worker limit reached; returning silence");
        stream.complete(SILENCE.to_vec());
        return put(out, handle);
    }

    let spawn = std::thread::Builder::new()
        .name("larp-speech-synthesis".to_owned())
        .spawn(move || {
            struct ActiveGuard;
            impl Drop for ActiveGuard {
                fn drop(&mut self) {
                    ACTIVE_SYNTHESIS.fetch_sub(1, Ordering::AcqRel);
                }
            }
            let _active = ActiveGuard;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                synthesize(&words, ssml, voice_id.as_deref())
            }));
            let bytes = match result {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(error)) => {
                    tracing::warn!(%error, ssml, "speech: synthesis failed; using silence");
                    SILENCE.to_vec()
                }
                Err(_) => {
                    tracing::error!("speech: synthesis worker panicked; using silence");
                    SILENCE.to_vec()
                }
            };
            worker_stream.complete(bytes);
        });
    if let Err(error) = spawn {
        ACTIVE_SYNTHESIS.fetch_sub(1, Ordering::AcqRel);
        tracing::warn!(%error, "speech: worker did not start; using silence");
        stream.complete(SILENCE.to_vec());
    }

    tracing::debug!(
        stream_id = id,
        text_bytes = text_len,
        ssml,
        "speech: synthesis queued"
    );
    put(out, handle)
}

extern "system" fn create_text(
    _: This,
    synthesizer: *const u8,
    words: *const c_char,
    out: *mut *const u8,
) -> HRESULT {
    create_stream(synthesizer, words, out, false)
}

extern "system" fn create_ssml(
    _: This,
    synthesizer: *const u8,
    words: *const c_char,
    out: *mut *const u8,
) -> HRESULT {
    create_stream(synthesizer, words, out, true)
}

extern "system" fn stream_size(_: This, handle: *const u8, out: *mut usize) -> HRESULT {
    if out.is_null() {
        return invalid_handle();
    }
    let stream = streams()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(handle as Handle))
        .map(|entry| Arc::clone(&entry.stream));
    let Some(stream) = stream else {
        return invalid_handle();
    };
    stream.with_data(|bytes| put(out, bytes.len()))
}

extern "system" fn stream_data(
    _: This,
    handle: *const u8,
    size: usize,
    buffer: *mut u8,
    used: *mut usize,
) -> HRESULT {
    if buffer.is_null() {
        return super::xasync::E_NOT_SUFFICIENT_BUFFER;
    }
    let stream = streams()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(handle as Handle))
        .map(|entry| Arc::clone(&entry.stream));
    let Some(stream) = stream else {
        return invalid_handle();
    };
    stream.with_data(|bytes| {
        if size < bytes.len() {
            return super::xasync::E_NOT_SUFFICIENT_BUFFER;
        }
        // SAFETY: the caller provided size bytes and we checked that it is
        // at least the number of bytes copied below.
        unsafe { buffer.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        if !used.is_null() {
            // SAFETY: checked non-null; the title provides room for usize.
            unsafe { used.write(bytes.len()) };
        }
        S_OK
    })
}

static VTABLE: Methods<22> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),      // 0x18 closed captions
    missing::<4> as *const (),      // 0x20
    missing::<5> as *const (),      // 0x28 high contrast
    missing::<6> as *const (),      // 0x30 speech to text
    missing::<7> as *const (),      // 0x38
    enumerate_voices as *const (),  // 0x40
    create as *const (),            // 0x48
    close as *const (),             // 0x50
    set_default_voice as *const (), // 0x58
    set_custom_voice as *const (),  // 0x60
    create_text as *const (),       // 0x68 from text
    close as *const (),             // 0x70 a stream
    stream_size as *const (),       // 0x78
    stream_data as *const (),       // 0x80
    missing::<17> as *const (),     // 0x88 speech to text
    missing::<18> as *const (),     // 0x90
    missing::<19> as *const (),     // 0x98
    missing::<20> as *const (),     // 0xa0
    create_ssml as *const (),       // 0xa8 from SSML
]);

#[cfg(windows)]
fn synthesize(text: &str, ssml: bool, voice_id: Option<&str>) -> Result<Vec<u8>, String> {
    use windows::Media::SpeechSynthesis::SpeechSynthesizer;
    use windows::Storage::Streams::DataReader;
    use windows::Win32::System::WinRT::{RO_INIT_TYPE, RoInitialize};
    use windows::core::HSTRING;

    // SAFETY: each synthesis runs on its own worker thread and owns its WinRT
    // apartment and every interface created in it.
    unsafe { RoInitialize(RO_INIT_TYPE(1)) }
        .map_err(|error| format!("WinRT init: {error}"))?;
    let _apartment = WinRtApartment;
    let result = (|| {
        let synthesizer =
            SpeechSynthesizer::new().map_err(|error| format!("create synthesizer: {error}"))?;

        if let Some(requested) = voice_id {
            let voices = SpeechSynthesizer::AllVoices()
                .map_err(|error| format!("enumerate voices: {error}"))?;
            let mut selected = None;
            for index in 0..voices
                .Size()
                .map_err(|error| format!("voice count: {error}"))?
            {
                let voice = voices
                    .GetAt(index)
                    .map_err(|error| format!("get voice {index}: {error}"))?;
                let id = voice
                    .Id()
                    .map_err(|error| format!("voice id: {error}"))?
                    .to_string();
                let name = voice
                    .DisplayName()
                    .map_err(|error| format!("voice name: {error}"))?
                    .to_string();
                if id.eq_ignore_ascii_case(requested) || name.eq_ignore_ascii_case(requested) {
                    selected = Some(voice);
                    break;
                }
            }
            if let Some(voice) = selected {
                synthesizer
                    .SetVoice(&voice)
                    .map_err(|error| format!("select voice: {error}"))?;
            } else {
                tracing::warn!(
                    requested = requested,
                    "speech: requested voice is not installed; using system default"
                );
            }
        }

        let input = HSTRING::from(text);
        let operation = if ssml {
            synthesizer
                .SynthesizeSsmlToStreamAsync(&input)
                .map_err(|error| format!("start SSML synthesis: {error}"))?
        } else {
            synthesizer
                .SynthesizeTextToStreamAsync(&input)
                .map_err(|error| format!("start text synthesis: {error}"))?
        };
        let audio =
            block_on(operation).map_err(|error| format!("complete synthesis: {error}"))?;
        let size = audio
            .Size()
            .map_err(|error| format!("audio stream size: {error}"))?;
        if size == 0 || size > MAX_AUDIO_BYTES as u64 {
            return Err(format!("audio stream size out of range: {size}"));
        }

        let input = audio
            .GetInputStreamAt(0)
            .map_err(|error| format!("open audio stream: {error}"))?;
        let reader = DataReader::CreateDataReader(&input)
            .map_err(|error| format!("create audio reader: {error}"))?;
        let loaded = block_on(reader.LoadAsync(size as u32))
            .map_err(|error| format!("read audio stream: {error}"))?;
        if u64::from(loaded) != size {
            return Err(format!("short audio read: {loaded} of {size} bytes"));
        }
        let mut bytes = vec![0; size as usize];
        reader
            .ReadBytes(&mut bytes)
            .map_err(|error| format!("copy audio stream: {error}"))?;
        normalize_wave(&bytes)
    })();
    result
}

#[cfg(not(windows))]
fn synthesize(_text: &str, _ssml: bool, _voice_id: Option<&str>) -> Result<Vec<u8>, String> {
    Err("Windows speech synthesis is unavailable on this host".to_owned())
}

#[cfg(windows)]
struct ThreadWake(std::thread::Thread);

#[cfg(windows)]
impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

#[cfg(windows)]
fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

#[cfg(any(windows, test))]
fn normalize_wave(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("speech engine did not return a RIFF/WAVE stream".to_owned());
    }

    let mut cursor = 12usize;
    let mut format = None;
    let mut data = None;
    while cursor.checked_add(8).is_some_and(|end| end <= bytes.len()) {
        let id = &bytes[cursor..cursor + 4];
        let length = read_u32(bytes, cursor + 4)
            .ok_or_else(|| "truncated WAVE chunk header".to_owned())? as usize;
        let start = cursor + 8;
        let end = start
            .checked_add(length)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| "truncated WAVE chunk".to_owned())?;
        if id == b"fmt " {
            if length < 16 {
                return Err("short WAVE format chunk".to_owned());
            }
            let mut tag = read_u16(bytes, start).unwrap_or_default();
            if tag == 0xfffe && length >= 40 {
                const PCM_SUBFORMAT: [u8; 16] = [
                    1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113,
                ];
                if bytes.get(start + 24..start + 40) == Some(PCM_SUBFORMAT.as_slice()) {
                    tag = 1;
                }
            }
            format = Some((
                tag,
                read_u16(bytes, start + 2).unwrap_or_default(),
                read_u32(bytes, start + 4).unwrap_or_default(),
                read_u16(bytes, start + 14).unwrap_or_default(),
            ));
        } else if id == b"data" {
            data = Some(&bytes[start..end]);
        }
        cursor = end + (length & 1);
    }

    let (tag, channels, rate, bits) =
        format.ok_or_else(|| "WAVE stream has no format chunk".to_owned())?;
    let data = data.ok_or_else(|| "WAVE stream has no data chunk".to_owned())?;
    if tag != 1 || bits != 16 || !(channels == 1 || channels == 2) {
        return Err(format!(
            "unsupported speech WAVE format: tag={tag}, channels={channels}, bits={bits}"
        ));
    }
    if !(8_000..=192_000).contains(&rate) {
        return Err(format!("unsupported speech sample rate: {rate}"));
    }

    let frame_bytes = usize::from(channels) * 2;
    if data.is_empty() || data.len() % frame_bytes != 0 {
        return Err("invalid speech PCM data length".to_owned());
    }
    let input_frames = data.len() / frame_bytes;
    let output_frames = ((input_frames as u64 * u64::from(TARGET_RATE)
        + u64::from(rate) / 2)
        / u64::from(rate)) as usize;
    let output_bytes = output_frames
        .checked_mul(2)
        .filter(|size| (*size).checked_add(44).is_some_and(|total| total <= MAX_AUDIO_BYTES))
        .ok_or_else(|| "normalized speech stream is too large".to_owned())?;
    if output_frames == 0 {
        return Err("speech stream contains no complete samples".to_owned());
    }

    let sample_at = |frame: usize| -> i32 {
        let offset = frame * frame_bytes;
        let left = i16::from_le_bytes([data[offset], data[offset + 1]]) as i32;
        if channels == 1 {
            left
        } else {
            let right = i16::from_le_bytes([data[offset + 2], data[offset + 3]]) as i32;
            (left + right) / 2
        }
    };

    let mut pcm = Vec::with_capacity(output_bytes);
    for output in 0..output_frames {
        let position = output as f64 * f64::from(rate) / f64::from(TARGET_RATE);
        let first = (position.floor() as usize).min(input_frames - 1);
        let second = (first + 1).min(input_frames - 1);
        let fraction = position - position.floor();
        let a = sample_at(first);
        let b = sample_at(second);
        let sample = (a as f64 + (b - a) as f64 * fraction)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(wave_header(&pcm))
}

#[cfg(any(windows, test))]
fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?))
}

#[cfg(any(windows, test))]
fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?))
}

#[cfg(any(windows, test))]
fn wave_header(pcm: &[u8]) -> Vec<u8> {
    let data_size = pcm.len() as u32;
    let mut wave = Vec::with_capacity(44 + pcm.len());
    wave.extend_from_slice(b"RIFF");
    wave.extend_from_slice(&(36u32 + data_size).to_le_bytes());
    wave.extend_from_slice(b"WAVEfmt ");
    wave.extend_from_slice(&16u32.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&TARGET_RATE.to_le_bytes());
    wave.extend_from_slice(&(TARGET_RATE * 2).to_le_bytes());
    wave.extend_from_slice(&2u16.to_le_bytes());
    wave.extend_from_slice(&16u16.to_le_bytes());
    wave.extend_from_slice(b"data");
    wave.extend_from_slice(&data_size.to_le_bytes());
    wave.extend_from_slice(pcm);
    wave
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn voice_information_matches_the_x64_gdk_abi() {
        assert_eq!(std::mem::size_of::<VoiceInfo>(), 40);
        assert_eq!(std::mem::offset_of!(VoiceInfo, description), 0);
        assert_eq!(std::mem::offset_of!(VoiceInfo, display_name), 8);
        assert_eq!(std::mem::offset_of!(VoiceInfo, gender), 16);
        assert_eq!(std::mem::offset_of!(VoiceInfo, voice_id), 24);
        assert_eq!(std::mem::offset_of!(VoiceInfo, language), 32);
    }

    #[test]
    fn synthesizer_handles_are_unique_and_released() {
        let mut first = std::ptr::null();
        let mut second = std::ptr::null();
        assert_eq!(create(&OBJECT, &mut first), S_OK);
        assert_eq!(create(&OBJECT, &mut second), S_OK);
        assert!(!first.is_null());
        assert!(!second.is_null());
        assert_ne!(first, second);

        assert_eq!(close(&OBJECT, first), S_OK);
        assert_eq!(close(&OBJECT, second), S_OK);
        let table = synthesizers().lock().unwrap_or_else(|error| error.into_inner());
        assert!(!table.contains_key(&(first as Handle)));
        assert!(!table.contains_key(&(second as Handle)));
    }

    #[test]
    fn stream_callbacks_keep_concurrent_buffers_independent() {
        let first_token = next_token();
        let first_handle = (&*first_token as *const HandleToken).cast::<u8>();
        let first_stream = Arc::new(Stream::pending());
        first_stream.complete(vec![1, 2, 3]);
        streams()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                first_handle as Handle,
                StreamEntry {
                    _token: first_token,
                    stream: Arc::clone(&first_stream),
                },
            );

        let second_token = next_token();
        let second_handle = (&*second_token as *const HandleToken).cast::<u8>();
        let second_stream = Arc::new(Stream::pending());
        second_stream.complete(vec![4, 5]);
        streams()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                second_handle as Handle,
                StreamEntry {
                    _token: second_token,
                    stream: Arc::clone(&second_stream),
                },
            );

        let mut first_size = 0;
        let mut second_size = 0;
        assert_eq!(stream_size(&OBJECT, first_handle, &mut first_size), S_OK);
        assert_eq!(stream_size(&OBJECT, second_handle, &mut second_size), S_OK);
        assert_eq!(first_size, 3);
        assert_eq!(second_size, 2);

        let mut first_buffer = [0; 3];
        let mut second_buffer = [0; 2];
        let mut first_used = 0;
        let mut second_used = 0;
        assert_eq!(
            stream_data(
                &OBJECT,
                first_handle,
                first_buffer.len(),
                first_buffer.as_mut_ptr(),
                &mut first_used,
            ),
            S_OK
        );
        assert_eq!(
            stream_data(
                &OBJECT,
                second_handle,
                second_buffer.len(),
                second_buffer.as_mut_ptr(),
                &mut second_used,
            ),
            S_OK
        );
        assert_eq!(first_buffer, [1, 2, 3]);
        assert_eq!(second_buffer, [4, 5]);
        assert_eq!(first_used, 3);
        assert_eq!(second_used, 2);
        assert_eq!(
            stream_data(
                &OBJECT,
                first_handle,
                2,
                first_buffer.as_mut_ptr(),
                &mut first_used,
            ),
            super::super::xasync::E_NOT_SUFFICIENT_BUFFER
        );

        assert_eq!(close(&OBJECT, first_handle), S_OK);
        assert_eq!(close(&OBJECT, second_handle), S_OK);
    }

    fn source_wave(rate: u32, channels: u16, pcm: &[u8]) -> Vec<u8> {
        let block = channels * 2;
        let mut wave = Vec::with_capacity(44 + pcm.len());
        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&16u32.to_le_bytes());
        wave.extend_from_slice(&1u16.to_le_bytes());
        wave.extend_from_slice(&channels.to_le_bytes());
        wave.extend_from_slice(&rate.to_le_bytes());
        wave.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
        wave.extend_from_slice(&block.to_le_bytes());
        wave.extend_from_slice(&16u16.to_le_bytes());
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wave.extend_from_slice(pcm);
        wave
    }

    fn extensible_source_wave(rate: u32, channels: u16, pcm: &[u8]) -> Vec<u8> {
        let block = channels * 2;
        let mut wave = Vec::with_capacity(68 + pcm.len());
        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&(60u32 + pcm.len() as u32).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&40u32.to_le_bytes());
        wave.extend_from_slice(&0xfffeu16.to_le_bytes());
        wave.extend_from_slice(&channels.to_le_bytes());
        wave.extend_from_slice(&rate.to_le_bytes());
        wave.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
        wave.extend_from_slice(&block.to_le_bytes());
        wave.extend_from_slice(&16u16.to_le_bytes());
        wave.extend_from_slice(&22u16.to_le_bytes());
        wave.extend_from_slice(&16u16.to_le_bytes());
        wave.extend_from_slice(&(if channels == 1 { 4u32 } else { 3u32 }).to_le_bytes());
        wave.extend_from_slice(&[
            1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113,
        ]);
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wave.extend_from_slice(pcm);
        wave
    }

    #[test]
    fn normalizes_stereo_22050_pcm_to_mono_16khz() {
        let samples: [i16; 8] = [1000, 3000, 2000, 4000, 3000, 5000, 4000, 6000];
        let pcm: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        let normalized = normalize_wave(&source_wave(22_050, 2, &pcm)).unwrap();
        assert_eq!(&normalized[..4], b"RIFF");
        assert_eq!(read_u16(&normalized, 22), Some(1));
        assert_eq!(read_u32(&normalized, 24), Some(TARGET_RATE));
        assert_eq!(read_u16(&normalized, 34), Some(16));
        assert_eq!(read_u32(&normalized, 40), Some(6));
        assert_eq!(normalized.len(), 50);
    }

    #[test]
    fn preserves_16khz_mono_sample_count() {
        let samples: [i16; 4] = [-100, 0, 100, 200];
        let pcm: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        let normalized = normalize_wave(&source_wave(TARGET_RATE, 1, &pcm)).unwrap();
        assert_eq!(read_u32(&normalized, 40), Some(8));
        assert_eq!(&normalized[44..], pcm.as_slice());
    }

    #[test]
    fn normalizes_extensible_pcm() {
        let samples: [i16; 2] = [100, -100];
        let pcm: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        let normalized =
            normalize_wave(&extensible_source_wave(TARGET_RATE, 1, &pcm)).unwrap();
        assert_eq!(read_u32(&normalized, 40), Some(4));
        assert_eq!(&normalized[44..], pcm.as_slice());
    }

    #[test]
    fn rejects_non_pcm_and_truncated_streams() {
        let mut compressed = source_wave(TARGET_RATE, 1, &[0; 4]);
        compressed[20..22].copy_from_slice(&3u16.to_le_bytes());
        assert!(normalize_wave(&compressed).is_err());
        assert!(normalize_wave(b"RIFF").is_err());
    }
}
