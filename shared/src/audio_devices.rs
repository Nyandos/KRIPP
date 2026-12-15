use anyhow::{Context, Result};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};

/// Active Windows audio capture (microphone) endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInputDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(anyhow::anyhow!("CoInitializeEx failed: {:?}", hr))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn read_device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let pwstr = device.GetId().context("IMMDevice::GetId failed")?;
        let s = pwstr.to_string().unwrap_or_default();
        CoTaskMemFree(Some(pwstr.as_ptr() as *const _));
        Ok(s)
    }
}

fn read_device_friendly_name(device: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
            return "Unknown Microphone".to_string();
        };
        let Ok(mut prop) = store.GetValue(&PKEY_Device_FriendlyName) else {
            return "Unknown Microphone".to_string();
        };
        let name = prop.to_string();
        let _ = PropVariantClear(&mut prop);
        if name.trim().is_empty() {
            "Unknown Microphone".to_string()
        } else {
            name
        }
    }
}

/// Enumerate all active Windows microphone (capture) endpoints.
/// Default device is listed first when available.
pub fn list_mic_devices() -> Result<Vec<AudioInputDevice>> {
    let _com = ComGuard::init()?;

    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;

        let default_id = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .ok()
            .and_then(|d| read_device_id(&d).ok());

        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .context("EnumAudioEndpoints(eCapture) failed")?;

        let count = collection.GetCount().unwrap_or(0);
        let mut devices = Vec::with_capacity(count as usize);

        for i in 0..count {
            if let Ok(dev) = collection.Item(i) {
                if let Ok(id) = read_device_id(&dev) {
                    let name = read_device_friendly_name(&dev);
                    let is_default = default_id.as_deref() == Some(id.as_str());
                    devices.push(AudioInputDevice {
                        id,
                        name,
                        is_default,
                    });
                }
            }
        }

        // Sort default device first, then alphabetically by friendly name.
        devices.sort_by(|a, b| b.is_default.cmp(&a.is_default).then_with(|| a.name.cmp(&b.name)));
        Ok(devices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_mic_devices_runs_without_error() {
        let devices = list_mic_devices().expect("list_mic_devices should succeed on Windows");
        for d in &devices {
            assert!(!d.id.is_empty());
            assert!(!d.name.is_empty());
        }
    }
}
