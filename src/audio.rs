use std::sync::mpsc::{channel, Sender};
use std::time::Duration;

use windows::core::{implement, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, PROPERTYKEY, WPARAM};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_VOLUME_MUTE, VK_VOLUME_UP};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_VOLUME: u32 = WM_APP + 4;
pub const WM_MIC: u32 = WM_APP + 14;
pub const WM_MIC_FOUND: u32 = WM_APP + 21;
const RECHECK: Duration = Duration::from_secs(30);

fn percent(level: f32) -> u8 {
    (level.clamp(0.0, 1.0) * 100.0).round() as u8
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeWatch(isize, u32);

impl IAudioEndpointVolumeCallback_Impl for VolumeWatch_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if let Some(d) = unsafe { data.as_ref() } {
            let msg = (WPARAM(percent(d.fMasterVolume) as usize), LPARAM(d.bMuted.as_bool() as isize));
            unsafe { let _ = PostMessageW(Some(HWND(self.0 as _)), self.1, msg.0, msg.1); }
        }
        Ok(())
    }
}

type Watched = Option<(String, IAudioEndpointVolume, IAudioEndpointVolumeCallback)>;

enum Ask {
    VolumeKey(u16),
    DefaultDeviceChanged,
}

#[implement(IMMNotificationClient)]
struct DeviceWatch(Sender<Ask>);

impl IMMNotificationClient_Impl for DeviceWatch_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, _: EDataFlow, role: ERole, _: &PCWSTR) -> windows::core::Result<()> {
        if role == eMultimedia {
            let _ = self.0.send(Ask::DefaultDeviceChanged);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

pub struct Mixer(Sender<Ask>);

impl Mixer {
    pub fn start(host: HWND) -> Self {
        let (asks, asked) = channel();
        let (changes, host) = (asks.clone(), host.0 as isize);
        crate::system::spawn("audio", move || {
            unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
            let Some(mut audio) = Audio::new() else { return };
            let watch: IMMNotificationClient = DeviceWatch(changes).into();
            let _ = unsafe { audio.devices.RegisterEndpointNotificationCallback(&watch) };
            loop {
                audio.follow_defaults(HWND(host as _));
                while let Ok(Ask::VolumeKey(vk)) = asked.recv_timeout(RECHECK) {
                    audio.volume_key(vk);
                }
            }
        });
        Mixer(asks)
    }

    pub fn volume_key(&self, vk: u16) {
        let _ = self.0.send(Ask::VolumeKey(vk));
    }
}

struct Audio {
    devices: IMMDeviceEnumerator,
    speaker: Watched,
    mic: Watched,
    mic_found: bool,
}

impl Audio {
    fn new() -> Option<Self> {
        let devices = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
        Some(Audio { devices, speaker: None, mic: None, mic_found: false })
    }

    fn follow_defaults(&mut self, host: HWND) {
        if Self::follow(&self.devices, &mut self.speaker, host, eRender, WM_VOLUME) {
            crate::connectivity::nudge();
        }
        if Self::follow(&self.devices, &mut self.mic, host, eCapture, WM_MIC) || !self.mic_found {
            if let Some(muted) = self.mic_muted() {
                self.mic_found = true;
                unsafe { let _ = PostMessageW(Some(host), WM_MIC_FOUND, WPARAM(0), LPARAM(muted as isize)); }
            }
        }
    }

    fn endpoint(&self, flow: EDataFlow) -> Option<IAudioEndpointVolume> {
        unsafe {
            let dev = self.devices.GetDefaultAudioEndpoint(flow, eMultimedia).ok()?;
            dev.Activate(CLSCTX_ALL, None).ok()
        }
    }

    fn follow(devices: &IMMDeviceEnumerator, slot: &mut Watched, hwnd: HWND, flow: EDataFlow, msg: u32) -> bool {
        unsafe {
            let Ok(dev) = devices.GetDefaultAudioEndpoint(flow, eMultimedia) else { return false };
            let Ok(raw) = dev.GetId() else { return false };
            let id = raw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(raw.0 as _));
            if slot.as_ref().is_some_and(|w| w.0 == id) {
                return false;
            }
            let moved = slot.is_some();
            if let Some((_, ep, cb)) = slot.take() {
                let _ = ep.UnregisterControlChangeNotify(&cb);
            }
            let Ok(ep) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) else { return false };
            let cb: IAudioEndpointVolumeCallback = VolumeWatch(hwnd.0 as isize, msg).into();
            if ep.RegisterControlChangeNotify(&cb).is_ok() {
                *slot = Some((id, ep, cb));
            }
            moved
        }
    }

    fn volume_key(&self, vk: u16) {
        let Some(ep) = self.endpoint(eRender) else { return };
        unsafe {
            if vk == VK_VOLUME_MUTE.0 {
                let muted = ep.GetMute().map_or(false, |m| m.as_bool());
                let _ = ep.SetMute(!muted, std::ptr::null());
                return;
            }
            let _ = ep.SetMute(false, std::ptr::null());
            let _ = if vk == VK_VOLUME_UP.0 { ep.VolumeStepUp(std::ptr::null()) } else { ep.VolumeStepDown(std::ptr::null()) };
        }
    }

    fn mic_muted(&self) -> Option<bool> {
        let ep = self.endpoint(eCapture)?;
        unsafe { Some(ep.GetMute().ok()?.as_bool()) }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        for (_, ep, cb) in [self.speaker.take(), self.mic.take()].into_iter().flatten() {
            unsafe { let _ = ep.UnregisterControlChangeNotify(&cb); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_rounds_and_clamps() {
        assert_eq!(percent(0.724), 72);
        assert_eq!(percent(0.725), 73);
        assert_eq!(percent(1.2), 100);
        assert_eq!(percent(-0.1), 0);
    }

    #[test]
    #[ignore]
    fn the_audio_thread_finds_the_microphone_and_hears_a_volume_change() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let host = CreateWindowExW(Default::default(), windows::core::w!("STATIC"), None, WS_POPUP, 0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None).unwrap();
            let heard = |wanted: u32| {
                let asked = std::time::Instant::now();
                let mut told = MSG::default();
                while asked.elapsed() < Duration::from_secs(3) {
                    if PeekMessageW(&mut told, Some(host), wanted, wanted, PM_REMOVE).as_bool() {
                        return Some((told.wParam.0, told.lParam.0 != 0, asked.elapsed()));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                None
            };
            let started = std::time::Instant::now();
            let _mixer = Mixer::start(host);
            println!("started in {:?}", started.elapsed());
            let own = Audio::new().unwrap();
            let mic = heard(WM_MIC_FOUND);
            println!("microphone {mic:?}");
            assert_eq!(mic.map(|(_, muted, _)| muted), own.mic_muted());
            let speaker = own.endpoint(eRender).unwrap();
            let level = speaker.GetMasterVolumeLevelScalar().unwrap();
            let nudged = if level > 0.5 { level - 0.004 } else { level + 0.004 };
            for to in [nudged, level] {
                speaker.SetMasterVolumeLevelScalar(to, std::ptr::null()).unwrap();
            }
            let volume = heard(WM_VOLUME);
            println!("volume {volume:?}");
            assert!(volume.is_some_and(|(pct, ..)| pct.abs_diff(percent(level) as usize) <= 1));
            DestroyWindow(host).unwrap();
        }
    }
}
