//! Sink de vídeo: v4l2loopback via ioctl/write diretos (sem crates).
//!
//! O dispositivo é aberto somente para escrita. Configuramos o formato com
//! `VIDIOC_S_FMT` (NV12, dimensões do handshake) e depois escrevemos cada frame
//! decodificado com `write(2)`. Em `--dry-run`, nada é aberto e os frames são
//! descartados.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::raw::{c_int, c_ulong, c_void};

/// `V4L2_BUF_TYPE_VIDEO_OUTPUT` (o loopback consome via write).
const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
/// `V4L2_FIELD_NONE`.
const V4L2_FIELD_NONE: u32 = 1;
/// `V4L2_COLORSPACE_SRGB`.
const V4L2_COLORSPACE_SRGB: u32 = 8;
/// FourCC `NV12` em little-endian.
const V4L2_PIX_FMT_NV12: u32 = 0x3231_564E;
/// `VIDIOC_S_FMT` em x86_64 (`_IOWR('V', 5, struct v4l2_format)`).
const VIDIOC_S_FMT: c_ulong = 0xC0D0_5605;
/// Tamanho de `struct v4l2_format` no kernel Linux (x86_64).
const V4L2_FORMAT_SIZE: usize = 208;

extern "C" {
    // O std já linka a libc no Linux; declaramos apenas os símbolos usados.
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
}

/// `struct v4l2_pix_format` (parte da união de `v4l2_format`).
///
/// Todos os campos são `__u32`; o tamanho é 48 bytes e cabe nos 204 bytes da
/// união. A união do C (`ycbcr_enc`/`hsv_enc`) é representada por um único u32,
/// o que mantém o layout idêntico.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

/// `struct v4l2_format`: tipo (u32), 4 bytes de padding e união de 200 bytes.
///
/// No kernel, a união começa no offset 8 (não 4): `v4l2_window` contém
/// ponteiros e força alinhamento de 8 bytes. Colocar `pix` no offset 4 faz o
/// kernel ler `1080x8192` em vez de `1920x1080`.
#[repr(C)]
struct V4l2Format {
    type_: u32,
    _pad: u32,
    union_bytes: [u8; V4L2_FORMAT_SIZE - 8],
}

// Garante em tempo de compilação que o layout bate com o esperado pelo kernel.
const _: () = assert!(std::mem::size_of::<V4l2Format>() == V4L2_FORMAT_SIZE);
const _: () = assert!(std::mem::size_of::<V4l2PixFormat>() == 48);
const _: () = assert!(std::mem::size_of::<V4l2PixFormat>() <= V4L2_FORMAT_SIZE - 8);
const _: () = assert!(std::mem::offset_of!(V4l2Format, union_bytes) == 8);

/// Sink efetivo dos frames NV12.
pub enum Sink {
    /// Descarta os frames (teste de pipeline/decoder).
    DryRun,
    /// Escreve no dispositivo v4l2loopback.
    V4l2(V4l2Sink),
}

impl Sink {
    /// Abre e configura o sink.
    ///
    /// Em `dry_run` não toca em `/dev/video*`. Caso o dispositivo não exista
    /// ou o `VIDIOC_S_FMT` falhe, devolve uma mensagem com errno e instruções
    /// para carregar o v4l2loopback via `scripts/v4l2loopback.sh`.
    pub fn open(path: &str, width: u32, height: u32, dry_run: bool) -> Result<Self, String> {
        if dry_run {
            println!("[sink] --dry-run: frames NV12 serão descartados");
            return Ok(Self::DryRun);
        }

        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| open_error(path, &e))?;

        let sizeimage_u64 = width as u64 * height as u64 * 3 / 2;
        let sizeimage = u32::try_from(sizeimage_u64)
            .map_err(|_| format!("resolução grande demais para v4l2: {width}x{height}"))?;

        let pix = V4l2PixFormat {
            width,
            height,
            pixelformat: V4L2_PIX_FMT_NV12,
            field: V4L2_FIELD_NONE,
            bytesperline: width,
            sizeimage,
            colorspace: V4L2_COLORSPACE_SRGB,
            ..Default::default()
        };

        let mut format = V4l2Format {
            type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            _pad: 0,
            union_bytes: [0u8; V4L2_FORMAT_SIZE - 8],
        };

        // Copia os campos da pix_format para o início da união.
        let pix_bytes = unsafe {
            std::slice::from_raw_parts(
                &pix as *const V4l2PixFormat as *const u8,
                std::mem::size_of::<V4l2PixFormat>(),
            )
        };
        format.union_bytes[..pix_bytes.len()].copy_from_slice(pix_bytes);

        let fd = file.as_raw_fd();
        // SAFETY: `format` aponta para uma struct de 208 bytes com o layout
        // esperado por VIDIOC_S_FMT; o fd é válido enquanto `file` vive.
        let result = unsafe {
            ioctl(
                fd,
                VIDIOC_S_FMT,
                &mut format as *mut V4l2Format as *mut c_void,
            )
        };

        if result < 0 {
            let err = io::Error::last_os_error();
            return Err(sfmt_error(path, &err));
        }

        println!("[sink] {path} configurado: {width}x{height} NV12");
        Ok(Self::V4l2(V4l2Sink { file }))
    }

    /// Escreve um frame NV12 completo.
    pub fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        match self {
            Self::DryRun => Ok(()),
            Self::V4l2(sink) => sink.write_frame(frame),
        }
    }
}

/// Handle do dispositivo v4l2loopback já configurado.
pub struct V4l2Sink {
    file: File,
}

impl V4l2Sink {
    fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        write_all(self.file.as_raw_fd(), frame)
    }
}

/// `write(2)` em loop, tratando escritas parciais e EINTR.
fn write_all(fd: c_int, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: `data` é válido por `data.len()` bytes durante a chamada.
        let written = unsafe { write(fd, data.as_ptr() as *const c_void, data.len()) };
        if written < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "write retornou 0 ao escrever no v4l2",
            ));
        }
        data = &data[written as usize..];
    }
    Ok(())
}

fn open_error(path: &str, err: &io::Error) -> String {
    format!(
        "não foi possível abrir {path}: {err} (errno {}).\n  \
         Verifique se o módulo v4l2loopback está carregado e se você tem \
         acesso ao grupo `video`:\n    \
         ./scripts/v4l2loopback.sh\n    \
         pkexec usermod -aG video \"$USER\"   # depois faça logout/login",
        err.raw_os_error().unwrap_or(-1)
    )
}

fn sfmt_error(path: &str, err: &io::Error) -> String {
    format!(
        "VIDIOC_S_FMT falhou em {path}: {err} (errno {}).\n  \
         O dispositivo pode não ser um v4l2loopback ou já estar em uso.\n  \
         Carregue/recrie o dispositivo com:\n    \
         ./scripts/v4l2loopback.sh\n  \
         ou, manualmente:\n    \
         pkexec modprobe v4l2loopback video_nr=10 card_label=Camify \
         exclusive_caps=1 max_buffers=4",
        err.raw_os_error().unwrap_or(-1)
    )
}
