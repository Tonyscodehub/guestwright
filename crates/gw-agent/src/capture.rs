//! Each app window's own picture, for seamless mode: Windows.Graphics.Capture
//! per window (which sees a window even where others cover it), cropped to
//! what the host shows, and sent to the host: into shared memory if there
//! is some (it needs a driver), otherwise over the fast link as the tiles
//! that changed.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gw_seamless::protocol::Message;
use gw_seamless::surfaces::{Allocator, Surfaces, SLOTS};
use windows::core::Interface;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// A window to capture: its id, its visible frame and the part the host
/// shows (both in screen pixels: left, top, right, bottom).
pub struct Want {
    pub id: u64,
    pub frame: (i32, i32, i32, i32),
    pub content: (i32, i32, i32, i32),
}

struct Cap {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    slot: usize,
    /// Where its pixels go in the shared memory (offset, bytes).
    mem: Option<(usize, usize)>,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    last: Instant,
    /// Over the fast link: the last picture sent, its size and number, and
    /// whether the next must be whole.
    prev: Vec<u8>,
    prev_size: (u32, u32),
    frame: u64,
    whole: bool,
    whole_at: Instant,
    /// Logged what the first frame looked like.
    noted: bool,
}

/// Where pictures go.
enum Sink {
    Shared { shm: Surfaces, alloc: Allocator },
    Link,
}

/// Windows the host asked to have whole pictures of (it missed a frame).
static REFRESH: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

pub fn request_refresh(id: u64) {
    REFRESH.lock().unwrap().push(id);
}

pub struct Capturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    rt_device: IDirect3DDevice,
    sink: Sink,
    caps: HashMap<u64, Cap>,
    slots: [bool; SLOTS],
    /// Windows that can't be captured: don't keep trying.
    failed: HashSet<u64>,
    /// Things worth logging, from the last update.
    notes: Vec<String>,
}

fn d3d_device() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut last = Err(windows::core::Error::empty());
    // The VM's display has no 3D hardware: "hardware" is Windows' basic
    // render driver; WARP if even that's refused.
    for kind in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        let mut context = None;
        // SAFETY: plain device creation with out-parameters.
        let r = unsafe {
            D3D11CreateDevice(
                None,
                kind as D3D_DRIVER_TYPE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        match (r, device, context) {
            (Ok(()), Some(d), Some(c)) => return Ok((d, c)),
            (Err(e), _, _) => last = Err(e),
            _ => {}
        }
    }
    last
}

impl Capturer {
    /// Pictures into `shm` if given, else over the fast link.
    pub fn new(shm: Option<Surfaces>) -> Result<Self, String> {
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err("Windows can't capture windows here (Graphics Capture unsupported)".into());
        }
        let (device, context) = d3d_device().map_err(|e| format!("no Direct3D device: {e}"))?;
        let dxgi: IDXGIDevice = device.cast().map_err(|e| e.to_string())?;
        // SAFETY: wrapping our own device for WinRT.
        let rt_device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|i| i.cast())
            .map_err(|e| format!("no WinRT Direct3D device: {e}"))?;
        let sink = match shm {
            Some(shm) => {
                shm.init();
                // If the memory isn't really there (the host couldn't map
                // it), reads don't match writes, and every write would be
                // slow. Check.
                if !shm.ready() {
                    return Err("the shared memory doesn't read back what's written".into());
                }
                Sink::Shared { alloc: Allocator::new(shm.data_len()), shm }
            }
            None => Sink::Link,
        };
        Ok(Self { device, context, rt_device, sink, caps: HashMap::new(), slots: [false; SLOTS], failed: HashSet::new(), notes: vec![] })
    }

    fn start(&mut self, id: u64) -> Result<Cap, String> {
        let slot = self.slots.iter().position(|u| !u).ok_or("no free slots")?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| e.to_string())?;
        // SAFETY: a window handle from EnumWindows (may be gone: the call fails).
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(id as usize as *mut _)) }.map_err(|e| e.to_string())?;
        let size = item.Size().map_err(|e| e.to_string())?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&self.rt_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)
            .map_err(|e| e.to_string())?;
        let session = pool.CreateCaptureSession(&item).map_err(|e| e.to_string())?;
        // No pointer in the pictures: it would show in every window it's
        // over, covered or not. The host draws the one pointer itself.
        let _ = session.SetIsCursorCaptureEnabled(false);
        // The capture border is drawn on the guest's screen, which nobody
        // sees; ask anyway.
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture().map_err(|e| e.to_string())?;
        self.slots[slot] = true;
        Ok(Cap {
            _item: item,
            pool,
            session,
            size,
            slot,
            mem: None,
            staging: None,
            last: Instant::now() - Duration::from_secs(1),
            prev: vec![],
            prev_size: (0, 0),
            frame: 0,
            whole: true,
            whole_at: Instant::now(),
            noted: false,
        })
    }

    fn stop(&mut self, id: u64) {
        if let Some(c) = self.caps.remove(&id) {
            let _ = c.session.Close();
            let _ = c.pool.Close();
            self.slots[c.slot] = false;
            if let Sink::Shared { shm, alloc } = &mut self.sink {
                shm.clear(c.slot);
                if let Some((off, len)) = c.mem {
                    alloc.free(off, len);
                }
            }
        }
    }

    pub fn stop_all(&mut self) {
        let ids: Vec<u64> = self.caps.keys().copied().collect();
        for id in ids {
            self.stop(id);
        }
    }

    /// Capture `wants` (and stop capturing anything else); copy new frames
    /// across, each window at most ~30 times a second. Returns messages
    /// for the host's log.
    pub fn update(&mut self, wants: &[Want]) -> Vec<String> {
        let mut log = std::mem::take(&mut self.notes);
        let live: HashSet<u64> = wants.iter().map(|w| w.id).collect();
        let gone: Vec<u64> = self.caps.keys().filter(|id| !live.contains(id)).copied().collect();
        for id in gone {
            self.stop(id);
        }
        self.failed.retain(|id| live.contains(id));
        for id in std::mem::take(&mut *REFRESH.lock().unwrap()) {
            if let Some(c) = self.caps.get_mut(&id) {
                c.whole = true;
                // Send it even if nothing changes.
                c.prev.clear();
            }
        }
        for w in wants {
            if !self.caps.contains_key(&w.id) && !self.failed.contains(&w.id) {
                match self.start(w.id) {
                    Ok(c) => {
                        self.caps.insert(w.id, c);
                    }
                    Err(e) => {
                        self.failed.insert(w.id);
                        log.push(format!("can't capture window {:#x}: {e}", w.id));
                    }
                }
            }
            if let Err(e) = self.copy(w) {
                log.push(format!("capturing window {:#x}: {e}", w.id));
                self.stop(w.id);
                self.failed.insert(w.id);
            }
        }
        log
    }

    fn copy(&mut self, w: &Want) -> windows::core::Result<()> {
        let Some(c) = self.caps.get_mut(&w.id) else { return Ok(()) };
        // The newest frame waiting, if any.
        let mut frame = None;
        while let Ok(f) = c.pool.TryGetNextFrame() {
            frame = Some(f);
        }
        let Some(frame) = frame else { return Ok(()) };
        let content = frame.ContentSize()?;
        if content.Width != c.size.Width || content.Height != c.size.Height {
            // The window changed size: new buffers, and the next frame.
            c.pool.Recreate(&self.rt_device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, content)?;
            c.size = content;
            return Ok(());
        }
        if c.last.elapsed() < Duration::from_millis(30) {
            return Ok(());
        }
        c.last = Instant::now();
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: the frame's texture, used before the frame is dropped.
        let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: out-parameter.
        unsafe { tex.GetDesc(&mut desc) };
        let (tw, th) = (desc.Width.min(content.Width.max(0) as u32), desc.Height.min(content.Height.max(0) as u32));
        if c.staging.as_ref().is_none_or(|s| s.1 != desc.Width || s.2 != desc.Height) {
            let sd = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            // SAFETY: creating a texture with a valid description.
            unsafe { self.device.CreateTexture2D(&sd, None, Some(&mut staging))? };
            let Some(s) = staging else { return Ok(()) };
            c.staging = Some((s, desc.Width, desc.Height));
        }
        let Some((staging, _, _)) = &c.staging else { return Ok(()) };
        // What the host shows: the content rectangle, relative to the frame
        // (the captured picture starts at the visible frame's corner).
        let (fl, ft, _, _) = w.frame;
        let (cl, ct, cr, cb) = w.content;
        let x0 = (cl - fl).clamp(0, tw as i32) as u32;
        let y0 = (ct - ft).clamp(0, th as i32) as u32;
        let cw = ((cr - cl).max(0) as u32).min(tw - x0);
        let ch = ((cb - ct).max(0) as u32).min(th - y0);
        if !c.noted {
            c.noted = true;
            self.notes.push(format!(
                "capturing window {:#x}: picture {}×{}, frame {}×{}, showing {}×{} from ({x0}, {y0}) → {cw}×{ch}",
                w.id,
                desc.Width,
                desc.Height,
                w.frame.2 - w.frame.0,
                w.frame.3 - w.frame.1,
                cr - cl,
                cb - ct,
            ));
        }
        if cw == 0 || ch == 0 {
            return Ok(());
        }
        // The visible part, as tight BGRA rows.
        let mut pic = vec![0u8; cw as usize * ch as usize * 4];
        // SAFETY: copying the frame into our staging texture, then reading
        // it while mapped.
        unsafe {
            self.context.CopyResource(staging, &tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let base = m.pData as *const u8;
            let pitch = m.RowPitch as usize;
            let row = cw as usize * 4;
            for y in 0..ch as usize {
                let start = (y0 as usize + y) * pitch + x0 as usize * 4;
                std::ptr::copy_nonoverlapping(base.add(start), pic.as_mut_ptr().add(y * row), row);
            }
            self.context.Unmap(staging, 0);
        }
        let row = cw as usize * 4;
        match &mut self.sink {
            Sink::Shared { shm, alloc } => {
                let need = pic.len();
                if c.mem.is_none_or(|(_, len)| len < need) {
                    if let Some((off, len)) = c.mem.take() {
                        alloc.free(off, len);
                    }
                    // Room for it to grow a little without moving.
                    let len = need + need / 4;
                    match alloc.alloc(len) {
                        Some(off) => c.mem = Some((off, len)),
                        None => return Ok(()), // full: the host uses the screen instead
                    }
                }
                let Some((off, _)) = c.mem else { return Ok(()) };
                shm.write(c.slot, w.id, off, cw, ch, |y| &pic[y as usize * row..(y as usize + 1) * row]);
            }
            Sink::Link => {
                // A whole picture now and then, in case the host lost track.
                if c.whole_at.elapsed() > Duration::from_secs(10) {
                    c.whole = true;
                }
                let whole = c.whole || c.prev_size != (cw, ch);
                let tiles = gw_seamless::tiles::diff(if whole { None } else { Some(&c.prev) }, &pic, cw, ch);
                if tiles.is_empty() {
                    return Ok(());
                }
                let msg = Message::WindowTiles {
                    id: w.id,
                    width: cw,
                    height: ch,
                    frame: c.frame + 1,
                    base: if whole { 0 } else { c.frame },
                    tiles,
                };
                if crate::win::fast_send(&msg) {
                    c.frame += 1;
                    c.prev = pic;
                    c.prev_size = (cw, ch);
                    if whole {
                        c.whole = false;
                        c.whole_at = Instant::now();
                    }
                } else {
                    // No fast link (yet): start afresh when there is one.
                    c.whole = true;
                }
            }
        }
        Ok(())
    }
}
