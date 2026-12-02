//! Windows 10/11 (build 20348+) Application Process Loopback capture +
//! RAII default-render endpoint muting:
//! - `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK)` with
//!   `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE(GetCurrentProcessId())`
//!   captures every other app's audio *pre-mute* while excluding Project Vault
//!   (zero feedback loop).
//! - Pairing with `LocalEndpointMuteGuard` silences local Client speakers via
//!   `IAudioEndpointVolume::SetMute(true)` while streaming, and restores the
//!   exact prior mute state unconditionally on drop or `stop_all_audio`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use windows::core::{implement, Interface, IUnknown, GUID, HRESULT, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::{CloseHandle, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    DEVICE_STATE_ACTIVE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject,
    IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

use crate::error::{codes, StableError};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const LOOPBACK_SAMPLE_RATE: u32 = 48_000;
const LOOPBACK_CHANNELS: usize = 2;

#[repr(C)]
struct BlobPropVariant {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    blob: BLOB,
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationHandler {
    tx: Mutex<Option<mpsc::Sender<Result<IUnknown, String>>>>,
}

impl IAgileObject_Impl for ActivationHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        operation: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let res = match operation {
            None => Err("missing IActivateAudioInterfaceAsyncOperation".to_string()),
            Some(op) => {
                let mut hr = HRESULT(0);
                let mut iface: Option<IUnknown> = None;
                let call_res = unsafe { op.GetActivateResult(&mut hr, &mut iface) };
                match call_res {
                    Err(e) => Err(format!("GetActivateResult failed: {e}")),
                    Ok(()) if hr.is_err() => Err(format!("process loopback activation failed: 0x{:08x}", hr.0 as u32)),
                    Ok(()) => iface.ok_or_else(|| "activated interface was null".to_string()),
                }
            }
        };
        if let Ok(mut slot) = self.tx.lock() {
            if let Some(tx) = slot.take() {
                let _ = tx.send(res);
            }
        }
        Ok(())
    }
}

/// Captures 48 kHz stereo PCM for all Windows processes except Project Vault.
pub struct WinProcessLoopbackCapture {
    running: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

/// Result of opening Windows process loopback capture.
pub struct OpenedLoopback {
    pub capture: WinProcessLoopbackCapture,
    pub rx: mpsc::Receiver<Vec<f32>>,
    pub sample_rate: u32,
    pub channels: usize,
}

impl WinProcessLoopbackCapture {
    pub fn open_excluding_self() -> Result<OpenedLoopback, StableError> {
        let (pcm_tx, pcm_rx) = mpsc::sync_channel::<Vec<f32>>(64);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let running = Arc::new(AtomicBool::new(true));
        let running_bg = running.clone();

        let worker = std::thread::Builder::new()
            .name("vault-share-win-proc-loopback".into())
            .spawn(move || {
                unsafe { run_process_loopback_worker(running_bg, pcm_tx, ready_tx) };
            })
            .map_err(|e| StableError::new(codes::INTERNAL, format!("process loopback thread: {e}")))?;

        match ready_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(())) => Ok(OpenedLoopback {
                capture: Self {
                    running,
                    worker: Some(worker),
                },
                rx: pcm_rx,
                sample_rate: LOOPBACK_SAMPLE_RATE,
                channels: LOOPBACK_CHANNELS,
            }),
            Ok(Err(msg)) => {
                running.store(false, Ordering::SeqCst);
                let _ = worker.join();
                Err(StableError::new(codes::INTERNAL, msg))
            }
            Err(_) => {
                running.store(false, Ordering::SeqCst);
                Err(StableError::new(
                    codes::INTERNAL,
                    "Windows process loopback timed out starting",
                ))
            }
        }
    }
}

impl Drop for WinProcessLoopbackCapture {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

unsafe fn activate_process_audio_client() -> Result<IAudioClient, String> {
    let mut act_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let raw_prop = BlobPropVariant {
        vt: VT_BLOB.0,
        w_reserved1: 0,
        w_reserved2: 0,
        w_reserved3: 0,
        blob: BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (&mut act_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>(),
        },
    };
    assert_eq!(
        std::mem::size_of::<BlobPropVariant>(),
        std::mem::size_of::<PROPVARIANT>()
    );

    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler {
        tx: Mutex::new(Some(tx)),
    }
    .into();
    let _op = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some((&raw_prop as *const BlobPropVariant).cast::<PROPVARIANT>()),
        &handler,
    )
    .map_err(|e| format!("ActivateAudioInterfaceAsync failed: {e}"))?;

    let unknown = rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|_| "ActivateAudioInterfaceAsync timed out".to_string())??;
    unknown
        .cast::<IAudioClient>()
        .map_err(|e| format!("cast IAudioClient failed: {e}"))
}

fn make_waveformat(is_float: bool) -> WAVEFORMATEX {
    let bits: u16 = if is_float { 32 } else { 16 };
    let block_align: u16 = (LOOPBACK_CHANNELS as u16) * (bits / 8);
    WAVEFORMATEX {
        wFormatTag: if is_float { WAVE_FORMAT_IEEE_FLOAT } else { WAVE_FORMAT_PCM as u16 },
        nChannels: LOOPBACK_CHANNELS as u16,
        nSamplesPerSec: LOOPBACK_SAMPLE_RATE,
        nAvgBytesPerSec: LOOPBACK_SAMPLE_RATE * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

unsafe fn run_process_loopback_worker(
    running: Arc<AtomicBool>,
    pcm_tx: mpsc::SyncSender<Vec<f32>>,
    ready_tx: mpsc::Sender<Result<(), String>>,
) {
    let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED);
    let need_uninit = com_ok.is_ok();

    let setup = (|| -> Result<(IAudioClient, IAudioCaptureClient, windows::Win32::Foundation::HANDLE, bool), String> {
        let client = activate_process_audio_client()?;
        let stream_flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        let mut is_float = true;
        let fmt_f32 = make_waveformat(true);
        if client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, stream_flags, 0, 0, &fmt_f32, None)
            .is_err()
        {
            is_float = false;
            let fmt_i16 = make_waveformat(false);
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, stream_flags, 0, 0, &fmt_i16, None)
                .map_err(|e| format!("process loopback Initialize failed: {e}"))?;
        }
        let event = CreateEventW(None, false, false, None)
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        if let Err(e) = client.SetEventHandle(event) {
            let _ = CloseHandle(event);
            return Err(format!("SetEventHandle failed: {e}"));
        }
        let cap: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("GetService IAudioCaptureClient failed: {e}"))?;
        if let Err(e) = client.Start() {
            let _ = CloseHandle(event);
            return Err(format!("IAudioClient Start failed: {e}"));
        }
        Ok((client, cap, event, is_float))
    })();

    let (client, cap, event, is_float) = match setup {
        Ok(parts) => {
            let _ = ready_tx.send(Ok(()));
            parts
        }
        Err(msg) => {
            let _ = ready_tx.send(Err(msg));
            if need_uninit {
                CoUninitialize();
            }
            return;
        }
    };

    while running.load(Ordering::Relaxed) {
        let _ = WaitForSingleObject(event, 20);
        while let Ok(pkt_len) = cap.GetNextPacketSize() {
            if pkt_len == 0 {
                break;
            }
            let mut data_ptr = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            if cap
                .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                .is_err()
            {
                break;
            }
            if frames > 0 {
                let sample_count = (frames as usize) * LOOPBACK_CHANNELS;
                let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
                let out = if silent {
                    vec![0.0f32; sample_count]
                } else if is_float {
                    std::slice::from_raw_parts(data_ptr.cast::<f32>(), sample_count).to_vec()
                } else {
                    std::slice::from_raw_parts(data_ptr.cast::<i16>(), sample_count)
                        .iter()
                        .map(|&s| f32::from(s) / 32_768.0)
                        .collect()
                };
                let _ = pcm_tx.try_send(out);
            }
            let _ = cap.ReleaseBuffer(frames);
        }
    }

    let _ = client.Stop();
    let _ = CloseHandle(event);
    if need_uninit {
        CoUninitialize();
    }
}

struct SavedMute {
    device_ids: Vec<Vec<u16>>,
}

static SAVED_MUTE: OnceLock<Mutex<Option<SavedMute>>> = OnceLock::new();

fn saved_mute_slot() -> &'static Mutex<Option<SavedMute>> {
    SAVED_MUTE.get_or_init(|| Mutex::new(None))
}

unsafe fn com_init_guard() -> Option<bool> {
    let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
    if hr.is_ok() {
        Some(true)
    } else if hr == RPC_E_CHANGED_MODE {
        Some(false)
    } else {
        None
    }
}

unsafe fn read_pwstr_and_free(ptr: windows::core::PWSTR) -> Vec<u16> {
    if ptr.is_null() {
        return Vec::new();
    }
    let mut len = 0usize;
    while *ptr.0.add(len) != 0 {
        len += 1;
    }
    let out = std::slice::from_raw_parts(ptr.0, len + 1).to_vec();
    CoTaskMemFree(Some(ptr.0.cast()));
    out
}

unsafe fn try_mute_endpoint(dev: &IMMDevice, muted_ids: &mut Vec<Vec<u16>>) {
    let Ok(vol) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) else {
        return;
    };
    if vol.GetMute().map(|b| b.as_bool()).unwrap_or(false) {
        return;
    }
    if vol.SetMute(true, &GUID::zeroed()).is_ok() {
        if let Ok(id_ptr) = dev.GetId() {
            let id = read_pwstr_and_free(id_ptr);
            if !id.is_empty() && !muted_ids.iter().any(|existing| existing == &id) {
                muted_ids.push(id);
            }
        }
    }
}

/// Counts active Windows render endpoints via `MMDeviceEnumerator` (for health/unit checks).
pub fn count_active_render_endpoints() -> Result<u32, StableError> {
    let uninit = unsafe { com_init_guard() }
        .ok_or_else(|| StableError::new(codes::INTERNAL, "COM init failed for endpoint enumeration"))?;
    let res = (|| unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| StableError::new(codes::INTERNAL, format!("MMDeviceEnumerator: {e}")))?;
        let collection = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| StableError::new(codes::INTERNAL, format!("EnumAudioEndpoints: {e}")))?;
        collection
            .GetCount()
            .map_err(|e| StableError::new(codes::INTERNAL, format!("GetCount: {e}")))
    })();
    if uninit {
        unsafe { CoUninitialize() };
    }
    res
}

/// RAII guard that mutes ALL active Client playback endpoints while streaming
/// so audio is heard ONLY on the Server, and restores them cleanly on drop.
pub struct LocalEndpointMuteGuard {
    active: bool,
}

impl LocalEndpointMuteGuard {
    pub fn mute_all_active_renders() -> Result<(Self, usize), StableError> {
        let mut guard_slot = saved_mute_slot()
            .lock()
            .map_err(|_| StableError::new(codes::INTERNAL, "mute state lock poisoned"))?;
        if let Some(existing) = guard_slot.as_ref() {
            return Ok((Self { active: true }, existing.device_ids.len()));
        }
        let uninit = unsafe { com_init_guard() }
            .ok_or_else(|| StableError::new(codes::INTERNAL, "COM init failed for local mute"))?;
        let res = (|| unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| StableError::new(codes::INTERNAL, format!("MMDeviceEnumerator: {e}")))?;
            let mut muted_ids: Vec<Vec<u16>> = Vec::new();
            let collection = enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                .map_err(|e| StableError::new(codes::INTERNAL, format!("EnumAudioEndpoints: {e}")))?;
            let count = collection.GetCount().unwrap_or(0);
            for idx in 0..count {
                if let Ok(dev) = collection.Item(idx) {
                    try_mute_endpoint(&dev, &mut muted_ids);
                }
            }
            if muted_ids.is_empty() {
                if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                    try_mute_endpoint(&dev, &mut muted_ids);
                }
            }
            if muted_ids.is_empty() {
                return Ok((Self { active: false }, 0));
            }
            let muted_count = muted_ids.len();
            *guard_slot = Some(SavedMute { device_ids: muted_ids });
            eprintln!("[share] muted {muted_count} Client playback endpoint(s) (Server-only audio)");
            Ok((Self { active: true }, muted_count))
        })();
        if uninit {
            unsafe { CoUninitialize() };
        }
        res
    }
}

impl Drop for LocalEndpointMuteGuard {
    fn drop(&mut self) {
        if self.active {
            restore_local_mute_if_active();
        }
    }
}

/// Restores all Client playback endpoints muted by `LocalEndpointMuteGuard`.
pub fn restore_local_mute_if_active() {
    let saved = match saved_mute_slot().lock() {
        Ok(mut slot) => slot.take(),
        Err(_) => return,
    };
    let Some(saved) = saved else {
        return;
    };
    unsafe {
        let Some(uninit) = com_init_guard() else {
            return;
        };
        if let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            let mut restored = 0usize;
            for id in &saved.device_ids {
                if let Ok(dev) = enumerator.GetDevice(PCWSTR(id.as_ptr())) {
                    if let Ok(vol) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                        if vol.SetMute(false, &GUID::zeroed()).is_ok() {
                            restored += 1;
                        }
                    }
                }
            }
            if restored == 0 {
                if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                    if let Ok(vol) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                        let _ = vol.SetMute(false, &GUID::zeroed());
                    }
                }
            }
            eprintln!("[share] restored mute on {restored} Client playback endpoint(s)");
        }
        if uninit {
            CoUninitialize();
        }
    }
}
