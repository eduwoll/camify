//! Acesso direto ao usbfs do Linux (`/dev/bus/usb`) para o AOA.
//!
//! Sem libusb/crates externas: usamos os ioctls `USBDEVFS_*` do kernel.
//! Só o necessário para o Open Accessory: controle vendor, bulk e reset.
//! Os números de ioctl abaixo são a codificação `_IOC` do Linux para x86_64
//! (`linux/usbdevice_fs.h`); os testes conferem o layout das structs.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::raw::{c_int, c_ulong, c_void};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const USBDEVFS_CONTROL: c_ulong = 0xC018_5500;
const USBDEVFS_BULK: c_ulong = 0xC018_5502;
const USBDEVFS_CLAIMINTERFACE: c_ulong = 0x8004_550F;
const USBDEVFS_RELEASEINTERFACE: c_ulong = 0x8004_5510;
const USBDEVFS_RESET: c_ulong = 0x5514;

// ioctl do libc, na mesma assinatura variádica de `sink.rs`; o terceiro
// argumento é um ponteiro/valor de até 64 bits.
extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

#[repr(C)]
struct CtrlTransfer {
    b_request_type: u8,
    b_request: u8,
    w_value: u16,
    w_index: u16,
    w_length: u16,
    timeout: u32,
    data: *mut c_void,
}

#[repr(C)]
struct BulkTransfer {
    ep: u32,
    len: u32,
    timeout: u32,
    data: *mut c_void,
}

/// Um dispositivo USB encontrado no sysfs.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    /// Nome no sysfs (ex.: `2-1.5`), estável entre reenumerações na porta.
    pub name: String,
    pub sysfs: PathBuf,
    pub bus: u32,
    pub dev: u32,
    pub vid: u16,
    pub pid: u16,
    pub serial: Option<String>,
    /// String `product` do sysfs (ex.: SAMSUNG_Android).
    pub product: Option<String>,
}

impl DeviceInfo {
    pub fn path(&self) -> String {
        format!("/dev/bus/usb/{:03}/{:03}", self.bus, self.dev)
    }

    pub fn id(&self) -> String {
        format!("{:04x}:{:04x}", self.vid, self.pid)
    }
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn read_hex(path: &Path) -> Option<u16> {
    u16::from_str_radix(&read_trim(path)?, 16).ok()
}

fn read_num(path: &Path) -> Option<u32> {
    read_trim(path)?.parse().ok()
}

/// Lista os dispositivos USB visíveis no sysfs (sem hubs/roots).
pub fn devices() -> Vec<DeviceInfo> {
    let Ok(entries) = fs::read_dir("/sys/bus/usb/devices") else {
        return Vec::new();
    };

    let mut result = Vec::new();
    for entry in entries.flatten() {
        let sysfs = entry.path();
        let Some(vid) = read_hex(&sysfs.join("idVendor")) else {
            continue;
        };
        let Some(pid) = read_hex(&sysfs.join("idProduct")) else {
            continue;
        };
        let (Some(bus), Some(dev)) = (read_num(&sysfs.join("busnum")), read_num(&sysfs.join("devnum")))
        else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let serial = read_trim(&sysfs.join("serial"));
        let product = read_trim(&sysfs.join("product"));
        result.push(DeviceInfo {
            name,
            sysfs,
            bus,
            dev,
            vid,
            pid,
            serial,
            product,
        });
    }
    result
}

/// Dispositivo aberto no usbfs.
pub struct UsbDevice {
    pub info: DeviceInfo,
    file: File,
}

impl UsbDevice {
    pub fn open(info: DeviceInfo) -> Result<Self, String> {
        let path = info.path();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| {
                format!(
                    "não foi possível abrir {path}: {e}. Verifique a regra udev/permissão do usuário."
                )
            })?;
        Ok(Self { info, file })
    }

    /// Abre com retry curto: logo após reenumerar, o nó do `/dev/bus/usb`
    /// pode existir antes de o udev aplicar a permissão/ACL do usuário.
    pub fn open_with_retry(info: &DeviceInfo, timeout: Duration) -> Result<Self, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match Self::open(info.clone()) {
                Ok(device) => return Ok(device),
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    fn fd(&self) -> c_int {
        self.file.as_raw_fd()
    }

    fn ioctl(&self, request: c_ulong, arg: *mut c_void) -> io::Result<c_int> {
        // SAFETY: o fd está aberto e o argumento aponta para uma struct/vetor
        // válido durante a chamada (contrato do USBDEVFS_*).
        let ret = unsafe { ioctl(self.fd(), request, arg) };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(ret)
        }
    }
    /// Transferência de controle. `request_type` 0xC0 = IN vendor, 0x40 = OUT.
    pub fn control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> io::Result<()> {
        let mut transfer = CtrlTransfer {
            b_request_type: request_type,
            b_request: request,
            w_value: value,
            w_index: index,
            w_length: data.len() as u16,
            timeout: timeout_ms,
            data: data.as_mut_ptr() as *mut c_void,
        };
        self.ioctl(
            USBDEVFS_CONTROL,
            &mut transfer as *mut CtrlTransfer as *mut c_void,
        )?;
        Ok(())
    }

    /// Transferência bulk no endpoint `ep` (IN se bit 0x80, senão OUT).
    pub fn bulk(&self, ep: u8, data: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        let mut transfer = BulkTransfer {
            ep: ep as u32,
            len: data.len() as u32,
            timeout: timeout_ms,
            data: data.as_mut_ptr() as *mut c_void,
        };
        let ret = self.ioctl(
            USBDEVFS_BULK,
            &mut transfer as *mut BulkTransfer as *mut c_void,
        )?;
        Ok(ret as usize)
    }

    /// Reclama a interface (obrigatório no usbfs antes do bulk na AOA).
    pub fn claim_interface(&self, interface: u32) -> io::Result<()> {
        let mut value = interface;
        self.ioctl(
            USBDEVFS_CLAIMINTERFACE,
            &mut value as *mut u32 as *mut c_void,
        )?;
        Ok(())
    }

    pub fn release_interface(&self, interface: u32) -> io::Result<()> {
        let mut value = interface;
        self.ioctl(
            USBDEVFS_RELEASEINTERFACE,
            &mut value as *mut u32 as *mut c_void,
        )?;
        Ok(())
    }

    /// Reset de porta: força a reenumeração (usado para sair do AOA).
    ///
    /// `ENODEV`/`EPIPE` são esperados: o dispositivo já desconectou para
    /// reenumerar antes de o ioctl retornar.
    pub fn reset(&self) -> io::Result<()> {
        match self.ioctl(USBDEVFS_RESET, std::ptr::null_mut()) {
            Ok(_) => Ok(()),
            Err(err) if matches!(err.raw_os_error(), Some(19) | Some(32)) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Endpoints bulk (IN, OUT) da interface informada, lidos do sysfs.
    pub fn bulk_endpoints(&self, interface: u8) -> Result<(u8, u8), String> {
        let prefix = format!("{}:", self.info.name);
        let entries = fs::read_dir(&self.info.sysfs)
            .map_err(|e| format!("não foi possível listar {}: {e}", self.info.sysfs.display()))?;

        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) {
                continue;
            }
            let Some(number) = name.rsplit('.').next().and_then(|part| part.parse::<u8>().ok())
            else {
                continue;
            };
            if number != interface {
                continue;
            }

            let iface = entry.path();
            let mut ep_in = None;
            let mut ep_out = None;
            let Ok(eps) = fs::read_dir(&iface) else {
                continue;
            };
            for ep in eps.flatten() {
                let ep_name = ep.file_name().to_string_lossy().into_owned();
                if !ep_name.starts_with("ep_") {
                    continue;
                }
                let path = ep.path();
                let Some(address) = read_hex(&path.join("bEndpointAddress")) else {
                    continue;
                };
                let Some(attributes) = read_hex(&path.join("bmAttributes")) else {
                    continue;
                };
                // Bits 0..1: 0x02 = bulk.
                if attributes & 0x03 != 0x02 {
                    continue;
                }
                let address = address as u8;
                if address & 0x80 != 0 {
                    ep_in = Some(address);
                } else {
                    ep_out = Some(address);
                }
            }

            if let (Some(ep_in), Some(ep_out)) = (ep_in, ep_out) {
                return Ok((ep_in, ep_out));
            }
        }

        Err(format!(
            "interface {} sem endpoints bulk em {}",
            interface,
            self.info.sysfs.display()
        ))
    }
}

/// `true` se o erro é o EPROTO esperado quando o aparelho reenumera no AOA.
pub fn is_protocol_error(err: &io::Error) -> bool {
    err.raw_os_error() == Some(71)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structs_do_usbfs_tem_o_layout_esperado() {
        if std::mem::size_of::<usize>() == 8 {
            assert_eq!(std::mem::size_of::<CtrlTransfer>(), 24);
            assert_eq!(std::mem::size_of::<BulkTransfer>(), 24);
        }
    }

    #[test]
    fn ioctl_control_e_bulk() {
        // Confere a codificação _IOWR('U', nr, size) usada nos pedidos.
        assert_eq!(USBDEVFS_CONTROL, 0xC0185500);
        assert_eq!(USBDEVFS_BULK, 0xC0185502);
        assert_eq!(USBDEVFS_RESET, 0x5514);
    }
}
