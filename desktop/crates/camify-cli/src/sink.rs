//! Sink de vídeo: v4l2loopback via ioctl/write diretos (sem crates).
//!
//! O dispositivo é aberto somente para escrita. Configuramos o formato com
//! `VIDIOC_S_FMT` (NV12, dimensões do handshake) e depois escrevemos cada frame
//! decodificado com `write(2)`. Em `--dry-run`, nada é aberto e os frames são
//! descartados.

use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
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
/// `VIDIOC_G_FMT` em x86_64 (`_IOWR('V', 4, struct v4l2_format)`).
const VIDIOC_G_FMT: c_ulong = 0xC0D0_5604;
/// `V4L2_BUF_TYPE_VIDEO_CAPTURE` (lado leitor).
const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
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

        let fd = file.as_raw_fd();
        // SAFETY: fd é válido enquanto `file` vive; set_format monta a struct
        // de 208 bytes com o layout esperado por VIDIOC_S_FMT.
        if let Err(err) = set_format(fd, width, height) {
            return Err(sfmt_error(path, &err));
        }

        write_mode_file(width, height);
        println!("[sink] {path} configurado: {width}x{height} NV12");
        let sink = V4l2Sink {
            file,
            width,
            height,
            frames: Cell::new(0),
        };
        // O v4l2loopback só anuncia CAPTURE aos próximos leitores depois que
        // o produtor inicia o stream (o primeiro write adquire o token de
        // OUTPUT). Sem isso, o modo "sem consumidor" deixaria a câmera
        // invisível para o OBS/Chrome até o primeiro frame decodificado.
        let black = vec![0u8; nv12_size(width, height)];
        sink.write_frame(&black)
            .map_err(|err| format!("falha ao preparar o sink v4l2: {err}"))?;
        Ok(Self::V4l2(sink))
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
    width: u32,
    height: u32,
    frames: Cell<u64>,
}

impl V4l2Sink {
    fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        // Leitores podem configurar outro tamanho no loopback. Reafirmamos o
        // formato do produtor periodicamente para não entregar frames
        // incompatíveis com o que o próximo leitor espera.
        let n = self.frames.get() + 1;
        self.frames.set(n);
        if n % 60 == 0 {
            self.ensure_format();
        }
        write_all(self.file.as_raw_fd(), frame)
    }

    fn ensure_format(&self) {
        let Some((w, h)) = capture_size(self.file.as_raw_fd()) else {
            return;
        };
        if w == self.width && h == self.height {
            return;
        }
        eprintln!(
            "[sink] /dev/video10 estava em {w}x{h}; reafirmando {}x{}",
            self.width, self.height
        );
        if let Err(err) = set_format(self.file.as_raw_fd(), self.width, self.height) {
            eprintln!("[sink] falha ao reafirmar o formato: {err}");
        }
    }
}

/// Lê o tamanho atual do lado de captura (o que os leitores veem).
fn capture_size(fd: c_int) -> Option<(u32, u32)> {
    let mut format = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
        _pad: 0,
        union_bytes: [0u8; V4L2_FORMAT_SIZE - 8],
    };
    let rc = unsafe {
        ioctl(
            fd,
            VIDIOC_G_FMT,
            &mut format as *mut V4l2Format as *mut c_void,
        )
    };
    if rc != 0 {
        return None;
    }
    let width = u32::from_ne_bytes(format.union_bytes[0..4].try_into().ok()?);
    let height = u32::from_ne_bytes(format.union_bytes[4..8].try_into().ok()?);
    if width == 0 || height == 0 {
        None
    } else {
        Some((width, height))
    }
}

/// Reaplica o formato NV12 no lado de saída (produtor).
fn set_format(fd: c_int, width: u32, height: u32) -> io::Result<()> {
    let sizeimage = width as u64 * height as u64 * 3 / 2;
    let sizeimage = u32::try_from(sizeimage)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "resolução grande demais"))?;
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
    let bytes = unsafe {
        std::slice::from_raw_parts(
            &pix as *const V4l2PixFormat as *const u8,
            std::mem::size_of::<V4l2PixFormat>(),
        )
    };
    format.union_bytes[..bytes.len()].copy_from_slice(bytes);
    let rc = unsafe {
        ioctl(
            fd,
            VIDIOC_S_FMT,
            &mut format as *mut V4l2Format as *mut c_void,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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

/// Publica o modo atual para o `scripts/view.sh` (evita pedir o tamanho errado).
fn write_mode_file(width: u32, height: u32) {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    let path = format!("{dir}/camify.mode");
    let _ = fs::write(path, format!("{width}x{height}\n"));
}

/// Tamanho de um frame NV12 em bytes.
fn nv12_size(width: u32, height: u32) -> usize {
    width as usize * height as usize * 3 / 2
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
         O dispositivo pode não ser um v4l2loopback, estar em uso, ou um
         visualizador (ffplay/Cheese/Chrome) ainda estar aberto com o formato
         antigo. Feche-o e tente de novo; se persistir, rode
         scripts/reset-v4l2loopback.sh.\n  \
         Carregue/recrie o dispositivo com:\n    \
         ./scripts/v4l2loopback.sh\n  \
         ou, manualmente:\n    \
         pkexec modprobe v4l2loopback video_nr=10 card_label=Camify \
         exclusive_caps=1 max_buffers=2",
        err.raw_os_error().unwrap_or(-1)
    )
}
