//! `--test-encode` (solo con `devtools`): pasa un video por el encoder de Clippy, para comparar formatos y calidades con
//! las mismas imágenes.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;

use super::encoder::Encoder;
use super::mux;
use crate::config::Codec;
use crate::mf::Mf;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// `--test-encode <video> <salida.mp4> <h264|h265> <Mbps>`: decodifica `video` y le pasa cada cuadro al encoder de la
/// placa como si fuera la pantalla, con los mismos ajustes que al grabar (sin audio). Para comparar con la referencia,
/// cuadro por cuadro (por tiempo, ffmpeg empareja cada uno con el anterior de la referencia: los tiempos del clip quedan
/// unos microsegundos antes):
/// `ffmpeg -i <salida.mp4> -i <video> -lavfi "[0:v]setpts=N/(60*TB)[d];[1:v]setpts=N/(60*TB)[r];[d][r]libvmaf=shortest=1" -f null -`.
pub fn test_encode(args: &[String]) -> i32 {
    let mbps = args.get(3).and_then(|m| m.parse::<f64>().ok());
    let (Some(input), Some(out), Some(codec), Some(mbps)) = (args.first(), args.get(1), args.get(2), mbps) else {
        println!("uso: --test-encode <video> <salida.mp4> <h264|h265> <Mbps>");
        return 2;
    };
    let _mf = Mf::init();
    match unsafe { encode(Path::new(input), Path::new(out), Codec::from(codec.clone()), (mbps * 1e6) as u32) } {
        Ok(()) => 0,
        Err(e) => {
            println!("ERROR {e:?}");
            1
        }
    }
}

unsafe fn encode(input: &Path, out: &Path, codec: Codec, bitrate: u32) -> Result<()> {
    // La placa principal, con el dispositivo protegido para los hilos del encoder como el de la captura.
    let (mut device, mut context) = (None, None);
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        Some(&mut context),
    )?;
    let device: ID3D11Device = device.ok_or_else(|| anyhow!("sin dispositivo D3D11"))?;
    let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
    let luid = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid;

    let r = MFCreateSourceReaderFromURL(&HSTRING::from(input.as_os_str()), None)?;
    r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    r.SetStreamSelection(VIDEO, true)?;
    let native = r.GetNativeMediaType(VIDEO, 0)?;
    let size = native.GetUINT64(&MF_MT_FRAME_SIZE)?;
    let (w, h) = ((size >> 32) as u32, size as u32);
    let rate = native.GetUINT64(&MF_MT_FRAME_RATE)?;
    let fps = ((rate >> 32) as f64 / (rate as u32).max(1) as f64).round() as u32;
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
    r.SetCurrentMediaType(VIDEO, None, &t)?;
    let stride = r.GetCurrentMediaType(VIDEO)?.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(w);

    let mut enc = Encoder::new(&device, luid, (w, h), fps, codec, |_| bitrate)?;
    if enc.codec != codec {
        bail!("no arrancó el encoder {} de la placa", codec.label());
    }
    let frame_dur = 10_000_000 / fps as i64;
    let (mut packets, mut ready) = (Vec::new(), Vec::new());
    let mut nv12 = vec![0u8; (w * h * 3 / 2) as usize];
    let mut fed = 0i64;
    loop {
        let (mut flags, mut s) = (0u32, None);
        r.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut s))?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        let Some(s) = s else { continue };
        copy_nv12(&s, &mut nv12, (w, h), stride)?;
        // Una textura por cuadro: el encoder puede seguir leyendo las anteriores.
        let tex = texture(&device, (w, h), &nv12)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while enc.pending_input == 0 {
            if Instant::now() > deadline {
                bail!("el encoder dejó de pedir imágenes");
            }
            std::thread::sleep(Duration::from_millis(1));
            enc.poll(&mut ready)?;
            packets.append(&mut ready);
        }
        enc.feed(&tex, fed * frame_dur, frame_dur)?;
        fed += 1;
    }
    // Los últimos paquetes salen un rato después de la última imagen.
    let deadline = Instant::now() + Duration::from_secs(3);
    while (packets.len() as i64) < fed && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
        enc.poll(&mut ready)?;
        packets.append(&mut ready);
    }

    let video_type = enc.type_blob().ok_or_else(|| anyhow!("el encoder no tiene tipo de salida"))?;
    let first = packets.first().ok_or_else(|| anyhow!("el encoder no entregó ningún cuadro"))?;
    if !first.key {
        bail!("el primer cuadro no es clave");
    }
    let base = first.pts;
    let keys = packets.iter().filter(|p| p.key).count();
    let bytes: usize = packets.iter().map(|p| p.data.len()).sum();
    let n = packets.len();
    mux::write(mux::Job { path: out.to_path_buf(), video_type, packets, base, frame_dur, audio: None })?;
    let secs = n as f64 * frame_dur as f64 / 1e7;
    println!(
        "{} {:.1} Mbps pedidos, {w}x{h} @ {fps}: {fed} cuadros -> {n} ({keys} clave), {:.2} Mbps de video, encoder: {}",
        codec.label(),
        bitrate as f64 / 1e6,
        bytes as f64 * 8.0 / secs / 1e6,
        enc.name
    );
    Ok(())
}

/// Copia la imagen NV12 de `s` a `dst` con las filas juntas: el plano Y y después el UV intercalado. En la muestra el
/// UV empieza después de todas las filas que reservó el decodificador (1088 para un video de 1080, aunque su tipo diga
/// 1080): se cuentan con el tamaño del buffer.
unsafe fn copy_nv12(s: &IMFSample, dst: &mut [u8], (w, h): (u32, u32), stride: u32) -> Result<()> {
    let b = s.ConvertToContiguousBuffer()?;
    let b2 = b.cast::<IMF2DBuffer>().ok();
    let (mut p, mut pitch, mut len) = (std::ptr::null_mut(), stride as i32, 0u32);
    // Bytes de las filas reservadas (contando los dos planos) y cuántos tiene cada fila.
    let row_bytes = match &b2 {
        Some(b2) => {
            len = b2.GetContiguousLength()?;
            b2.Lock2D(&mut p, &mut pitch)?;
            w
        }
        None => {
            b.Lock(&mut p, None, Some(&mut len))?;
            stride
        }
    };
    let rows = (len as usize / row_bytes as usize * 2 / 3).max(h as usize);
    let (w, h) = (w as usize, h as usize);
    for row in 0..h * 3 / 2 {
        let src = if row < h { row } else { rows + row - h };
        std::ptr::copy_nonoverlapping(p.offset(src as isize * pitch as isize), dst.as_mut_ptr().add(row * w), w);
    }
    match &b2 {
        Some(b2) => b2.Unlock2D()?,
        None => b.Unlock()?,
    }
    Ok(())
}

/// Textura NV12 con la imagen `px` (filas juntas), como las que la conversión le pasa al encoder.
unsafe fn texture(device: &ID3D11Device, (w, h): (u32, u32), px: &[u8]) -> Result<ID3D11Texture2D> {
    let mut td = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let data = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as *const _, SysMemPitch: w, SysMemSlicePitch: 0 };
    let mut t = None;
    if device.CreateTexture2D(&td, Some(&data), Some(&mut t)).is_err() {
        td.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        device.CreateTexture2D(&td, Some(&data), Some(&mut t))?;
    }
    t.ok_or_else(|| anyhow!("sin textura"))
}
