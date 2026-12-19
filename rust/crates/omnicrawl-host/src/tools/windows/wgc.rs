use super::{super::error::ToolError, ffi, target::Target};
use std::{sync::mpsc, time::Duration};
use windows::{
    core::{factory, Interface},
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{HMODULE, HWND},
        Graphics::{Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*, Dxgi::IDXGIDevice},
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
        },
    },
};

type Request = (Target, mpsc::SyncSender<Result<Vec<u8>, String>>);
static QUEUE: std::sync::OnceLock<Option<mpsc::SyncSender<Request>>> = std::sync::OnceLock::new();

fn start() -> Option<mpsc::SyncSender<Request>> {
    let (tx, rx) = mpsc::sync_channel::<Request>(1);
    std::thread::Builder::new()
        .name("wgc".into())
        .spawn(move || {
            let _dpi = ffi::DpiGuard::enter();
            if let Err(e) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
                if let Ok((_, reply)) = rx.recv() {
                    let _ = reply.send(Err(e.to_string()));
                }
                return;
            }
            for (target, reply) in rx {
                let result = first_frame(&target).map_err(|e| e.to_string());
                let _ = reply.send(result);
            }
            unsafe { RoUninitialize() };
        })
        .ok()?;
    Some(tx)
}
pub(super) fn capture(target: &Target) -> Result<Vec<u8>, ToolError> {
    if !target.visible || target.cloaked {
        return Err(ToolError::new("WGC 不支持隐藏窗口。"));
    }
    let queue = QUEUE
        .get_or_init(start)
        .as_ref()
        .ok_or_else(|| ToolError::new("WGC 线程启动失败。"))?;
    let (tx, rx) = mpsc::sync_channel(1);
    queue
        .try_send((target.clone(), tx))
        .map_err(|_| ToolError::new("WGC 线程不可用或繁忙。"))?;
    rx.recv_timeout(Duration::from_millis(900))
        .map_err(|_| ToolError::new("WGC 取帧超时或线程退出。"))?
        .map_err(|e| ToolError::new(format!("WGC 取帧失败：{e}")))
}

fn first_frame(target: &Target) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if !GraphicsCaptureSession::IsSupported()? {
        return Err("系统不支持 Windows.Graphics.Capture".into());
    }
    let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(target.handle as _))? };
    let size = item.Size()?;
    if size.Width <= 0 || size.Height <= 0 || size.Width as i64 * size.Height as i64 > 100_000_000 {
        return Err("无效的窗口帧尺寸".into());
    }
    let (mut device, mut ctx) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?
    };
    let device = device.ok_or("没有 D3D11 设备")?;
    let ctx = ctx.ok_or("没有 D3D11 上下文")?;
    let runtime: IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)? }.cast()?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &runtime,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        size,
    )?;
    let session = pool.CreateCaptureSession(&item)?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);
    let (tx, rx) = mpsc::sync_channel(1);
    let token = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
        let _ = tx.try_send(());
        Ok(())
    }))?;
    let result = (|| -> Result<_, Box<dyn std::error::Error>> {
        session.StartCapture()?;
        rx.recv_timeout(Duration::from_millis(500))
            .map_err(|_| "等待首帧超时")?;
        let frame = pool.TryGetNextFrame()?;
        let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { surface.GetInterface()? };
        let actual = frame.ContentSize()?;
        if actual.Width != size.Width || actual.Height != size.Height {
            return Err("窗口大小已变化".into());
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width != size.Width as u32 || desc.Height != size.Height as u32 {
            return Err("帧尺寸不匹配".into());
        }
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.MiscFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
        let staging = staging.ok_or("无法分配暂存纹理")?;
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            ctx.CopyResource(&staging, &texture);
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?
        };
        let mut bounds = ffi::Rect::default();
        let mut dx = 0;
        let mut dy = 0;
        if unsafe {
            ffi::DwmGetWindowAttribute(
                target.handle as _,
                9,
                (&mut bounds as *mut ffi::Rect).cast(),
                std::mem::size_of::<ffi::Rect>() as u32,
            )
        } == 0
            && bounds.right - bounds.left == size.Width
            && bounds.bottom - bounds.top == size.Height
        {
            dx = (bounds.left as i64 - target.window_left).max(0);
            dy = (bounds.top as i64 - target.window_top).max(0);
        }
        let w = target.width();
        let h = target.height();
        let mut out = vec![0; (w * h * 4) as usize];
        let len = (w - dx).clamp(0, size.Width as i64) as usize * 4;
        if len > 0 && len <= map.RowPitch as usize {
            for y in 0..(h - dy).min(size.Height as i64) {
                let offset = (((y + dy) * w + dx) * 4) as usize;
                let src = unsafe {
                    std::slice::from_raw_parts(
                        map.pData
                            .cast::<u8>()
                            .add(y as usize * map.RowPitch as usize),
                        len,
                    )
                };
                out[offset..offset + len].copy_from_slice(src);
            }
        }
        unsafe { ctx.Unmap(&staging, 0) };
        for pixel in out.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        Ok(out)
    })();
    let _ = pool.RemoveFrameArrived(token);
    let _ = session.Close();
    let _ = pool.Close();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "需要可见窗口与 WGC 支持"]
    fn wgc_captures_visible_window() {
        let _dpi = ffi::DpiGuard::enter();
        let t = Target::resolve(unsafe { ffi::GetForegroundWindow() } as isize).unwrap();
        for _ in 0..3 {
            let pixels = capture(&t).unwrap();
            assert_eq!(pixels.len(), (t.width() * t.height() * 4) as usize);
            assert!(!super::super::capture::looks_blank(&pixels));
        }
    }
}
