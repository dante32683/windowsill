//! System sound (WASAPI loopback) and the microphone, mixed into one 48 kHz stereo track.
//! Each source runs only while its toggle is on, so the mic's privacy light is off otherwise.
//! A source follows the Windows default device (console role): `DeviceWatch` reports a change and the caller
//! reopens the source on the new default.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, PROPERTYKEY},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, EDataFlow, ERole,
            IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
            MMDeviceEnumerator, WAVEFORMATEX, eCapture, eConsole, eRender,
        },
        System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree},
    },
    core::{PCWSTR, Result, implement},
};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// A source further ahead than this drops its oldest audio, so drift can't build into a delay.
const MAX_BACKLOG: usize = (RATE as usize / 5) * CHANNELS as usize;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    System,
    Mic,
}

impl Kind {
    /// How a message names the source.
    pub fn name(self) -> &'static str {
        match self {
            Kind::System => "system audio",
            Kind::Mic => "the microphone",
        }
    }

    /// The data flow of the source's device: system sound is captured from a render device (loopback).
    fn flow(self) -> EDataFlow {
        match self {
            Kind::System => eRender,
            Kind::Mic => eCapture,
        }
    }
}

/// The default endpoint of `kind` in the console role, the one Glimpse opens and follows.
fn default_endpoint(kind: Kind) -> Result<IMMDevice> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        devices.GetDefaultAudioEndpoint(kind.flow(), eConsole)
    }
}

fn endpoint_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string();
        CoTaskMemFree(Some(id.0 as *const _));
        text.map_err(|_| windows::core::Error::from(E_FAIL))
    }
}

/// The ID of the current default device of `kind`; fails with `ERROR_NOT_FOUND` when none is left.
pub fn default_device(kind: Kind) -> Result<String> {
    endpoint_id(&default_endpoint(kind)?)
}

/// One running capture stream and the samples it has delivered but the mix hasn't used yet.
pub struct Source {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    queue: VecDeque<f32>,
    /// The endpoint ID of the device this stream captures, to tell a real change of default from a repeat.
    pub device: String,
}

impl Source {
    pub fn open(kind: Kind) -> Result<Source> {
        unsafe {
            let device = default_endpoint(kind)?;
            let id = endpoint_id(&device)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: CHANNELS as u16,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * CHANNELS * 4,
                nBlockAlign: (CHANNELS * 4) as u16,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if kind == Kind::System {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            // A 200 ms buffer, drained every video frame.
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Source { capture, client, queue: VecDeque::new(), device: id })
        }
    }

    /// Takes over the samples `old` had delivered but the mix hasn't used, when this source replaces it.
    pub fn inherit(&mut self, old: &mut Source) {
        self.queue = std::mem::take(&mut old.queue);
    }

    /// Moves everything the device has delivered into the queue (or drops it when `keep` is false).
    pub fn drain(&mut self, keep: bool) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags) = (0u32, 0u32);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                if keep {
                    let count = (frames * CHANNELS) as usize;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        self.queue.extend(std::iter::repeat_n(0.0, count));
                    } else {
                        self.queue.extend(std::slice::from_raw_parts(data as *const f32, count));
                    }
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        if !keep {
            self.queue.clear();
        }
        let excess = self.queue.len().saturating_sub(MAX_BACKLOG);
        self.queue.drain(..excess - excess % CHANNELS as usize);
        Ok(())
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        unsafe {
            // Teardown: the client is released right after, which stops it anyway.
            let _ = self.client.Stop();
        }
    }
}

/// Which sources' default device changed since they were last asked. Set by `Notifier` on a Windows thread.
#[derive(Default)]
struct Changed {
    system: AtomicBool,
    mic: AtomicBool,
}

impl Changed {
    /// Notes a default-device change. Only the console role counts: it's the one `Source::open` uses.
    fn record(&self, flow: EDataFlow, role: ERole) {
        if role != eConsole {
            return;
        }
        if flow == eRender {
            self.system.store(true, Ordering::Release);
        } else if flow == eCapture {
            self.mic.store(true, Ordering::Release);
        }
    }

    fn flag(&self, kind: Kind) -> &AtomicBool {
        if kind == Kind::System { &self.system } else { &self.mic }
    }
}

/// Receives Windows' device notifications. It runs on an MMDevice thread, so it only sets a flag: no COM calls, no
/// locks, and it never reads the device ID.
#[implement(IMMNotificationClient)]
struct Notifier(Arc<Changed>);

impl IMMNotificationClient_Impl for Notifier_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> Result<()> {
        self.0.record(flow, role);
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// Reports when the Windows default device changes. Windows repeats and bursts these (one change can arrive as four
/// calls), so a flag only means "look at `default_device` again".
pub struct DeviceWatch {
    changed: Arc<Changed>,
    devices: IMMDeviceEnumerator,
    /// Registration doesn't hold a reference, so this stays alive until `drop` has unregistered it.
    client: IMMNotificationClient,
}

impl DeviceWatch {
    pub fn start() -> Result<DeviceWatch> {
        let changed = Arc::new(Changed::default());
        let client: IMMNotificationClient = Notifier(changed.clone()).into();
        unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            devices.RegisterEndpointNotificationCallback(&client)?;
            Ok(DeviceWatch { changed, devices, client })
        }
    }

    /// Whether `kind`'s default device changed since the last call.
    pub fn take(&self, kind: Kind) -> bool {
        self.changed.flag(kind).swap(false, Ordering::AcqRel)
    }
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        // Teardown: nothing is left to do if Windows refuses, and the object is released right after either way.
        let _ = unsafe { self.devices.UnregisterEndpointNotificationCallback(&self.client) };
    }
}

/// Mixes `frames` stereo frames from the queues, padding a source that's short with silence, into 16-bit PCM.
pub fn mix(queues: &mut [&mut VecDeque<f32>], frames: usize) -> Vec<i16> {
    let count = frames * CHANNELS as usize;
    let mut out = vec![0.0f32; count];
    for queue in queues.iter_mut() {
        let take = count.min(queue.len());
        for (slot, sample) in out.iter_mut().zip(queue.drain(..take)) {
            *slot += sample;
        }
    }
    out.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16).collect()
}

/// The queue of a source, for `mix`.
pub fn queue(source: &mut Source) -> &mut VecDeque<f32> {
    &mut source.queue
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixing_sums_pads_and_clips() {
        let mut a: VecDeque<f32> = [0.25, 0.25, 0.9, 0.9].into_iter().collect();
        let mut b: VecDeque<f32> = [0.25, -0.25].into_iter().collect();
        let out = mix(&mut [&mut a, &mut b], 3);
        assert_eq!(out, vec![16384, 0, 29490, 29490, 0, 0]);
        assert!(a.is_empty() && b.is_empty());
        let mut loud: VecDeque<f32> = [1.0, 1.0].into_iter().collect();
        let mut more: VecDeque<f32> = [1.0, -3.0].into_iter().collect();
        assert_eq!(mix(&mut [&mut loud, &mut more], 1), vec![32767, -32767]);
    }

    #[test]
    fn only_the_console_role_marks_a_change() {
        use windows::Win32::Media::Audio::{eCommunications, eMultimedia};
        let changed = Changed::default();
        changed.record(eRender, eMultimedia);
        changed.record(eCapture, eCommunications);
        assert!(!changed.flag(Kind::System).load(Ordering::Acquire));
        assert!(!changed.flag(Kind::Mic).load(Ordering::Acquire));
        changed.record(eRender, eConsole);
        assert!(changed.flag(Kind::System).load(Ordering::Acquire));
        assert!(!changed.flag(Kind::Mic).load(Ordering::Acquire));
        changed.record(eCapture, eConsole);
        assert!(changed.flag(Kind::Mic).load(Ordering::Acquire));
    }

    #[test]
    fn silence_when_nothing_is_on() {
        assert_eq!(mix(&mut [], 2), vec![0; 4]);
    }
}
