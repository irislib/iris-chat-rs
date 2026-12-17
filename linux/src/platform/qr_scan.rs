use std::path::Path;
use std::rc::Rc;
use std::thread;

use adw::prelude::*;
use gtk::glib;

#[cfg(target_os = "linux")]
use gtk::gdk;
#[cfg(target_os = "linux")]
use image::ImageReader;
#[cfg(target_os = "linux")]
use std::cell::Cell;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::time::Duration;
#[cfg(target_os = "linux")]
use v4l::{buffer::Type, io::traits::CaptureStream, prelude::*, video::Capture, Device, FourCC};

pub fn decode_image_file(path: &Path) -> Option<String> {
    let img = image::open(path).ok()?;
    let luma = img.to_luma8();
    let mut prepared = rqrr::PreparedImage::prepare(luma);
    prepared
        .detect_grids()
        .into_iter()
        .find_map(|grid| grid.decode().ok().map(|(_, content)| content))
}

pub fn pick_and_decode<F: Fn(String) + 'static>(parent: Option<&gtk::Window>, on_result: F) {
    let dialog = gtk::FileDialog::builder()
        .title("Scan code from image")
        .build();
    let on_result = Rc::new(on_result);
    dialog.open(parent, gtk::gio::Cancellable::NONE, move |result| {
        let Ok(file) = result else {
            return;
        };
        let Some(path) = file.path() else {
            return;
        };
        let (tx, rx) = async_channel::bounded::<Option<String>>(1);
        thread::spawn(move || {
            let decoded = decode_image_file(&path);
            let _ = tx.send_blocking(decoded);
        });
        let on_result = Rc::clone(&on_result);
        glib::MainContext::default().spawn_local(async move {
            if let Ok(Some(text)) = rx.recv().await {
                (on_result)(text);
            }
        });
    });
}

#[cfg(target_os = "linux")]
pub fn camera_available() -> bool {
    Device::new(0).is_ok()
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub fn camera_available() -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
pub fn open_scanner<F: Fn(String) + 'static>(parent: Option<&gtk::Window>, on_result: F) {
    pick_and_decode(parent, on_result);
}

#[cfg(target_os = "linux")]
pub fn open_scanner<F: Fn(String) + 'static>(parent: Option<&gtk::Window>, on_result: F) {
    if !camera_available() {
        // Fall back to image-file scanning when no camera is reachable
        // (e.g. dev container without device passthrough).
        pick_and_decode(parent, on_result);
        return;
    }

    let dialog = adw::Dialog::builder()
        .title("Scan code")
        .content_width(360)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(20);
    content.set_margin_bottom(20);
    content.set_margin_start(20);
    content.set_margin_end(20);

    let picture = gtk::Picture::new();
    picture.set_size_request(320, 240);
    picture.set_can_shrink(true);
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.add_css_class("card");
    content.append(&picture);

    let status = gtk::Label::new(Some("Point the camera at a code"));
    status.add_css_class("dim-label");
    status.set_wrap(true);
    content.append(&status);

    let pick_image = gtk::Button::with_label("Pick image instead");
    pick_image.add_css_class("flat");
    content.append(&pick_image);

    dialog.set_child(Some(&content));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let (frame_tx, frame_rx) = async_channel::bounded::<CameraFrame>(2);
    let (outcome_tx, outcome_rx) = async_channel::bounded::<CameraOutcome>(2);

    let stop_for_thread = stop_flag.clone();
    thread::spawn(move || {
        capture_loop(stop_for_thread, frame_tx, outcome_tx);
    });

    let pic_for_frames = picture.downgrade();
    glib::MainContext::default().spawn_local(async move {
        while let Ok(frame) = frame_rx.recv().await {
            let Some(pic) = pic_for_frames.upgrade() else {
                break;
            };
            if frame.width == 0
                || frame.height == 0
                || frame.width > i32::MAX as u32
                || frame.height > i32::MAX as u32
            {
                continue;
            }
            let Some(stride) = (frame.width as usize).checked_mul(3) else {
                continue;
            };
            let Some(needed) = stride.checked_mul(frame.height as usize) else {
                continue;
            };
            if frame.rgb.len() < needed {
                continue;
            }
            let bytes = glib::Bytes::from_owned(frame.rgb);
            let texture = gdk::MemoryTexture::new(
                frame.width as i32,
                frame.height as i32,
                gdk::MemoryFormat::R8g8b8,
                &bytes,
                stride,
            );
            pic.set_paintable(Some(&texture));
        }
    });

    let delivered = Rc::new(Cell::new(false));
    let deliver: Rc<dyn Fn(String)> = {
        let delivered = Rc::clone(&delivered);
        let stop = Arc::clone(&stop_flag);
        let dialog = dialog.downgrade();
        let on_result = Rc::new(on_result);
        Rc::new(move |text: String| {
            if delivered.replace(true) {
                return;
            }
            stop.store(true, Ordering::SeqCst);
            (on_result)(text);
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
        })
    };

    let deliver_for_camera = Rc::clone(&deliver);
    let status_for_error = status.downgrade();
    let picture_for_error = picture.downgrade();
    glib::MainContext::default().spawn_local(async move {
        while let Ok(outcome) = outcome_rx.recv().await {
            match outcome {
                CameraOutcome::Matched(text) => {
                    deliver_for_camera(text);
                    break;
                }
                CameraOutcome::Error(message) => {
                    if let Some(status) = status_for_error.upgrade() {
                        status.set_label(message);
                    }
                    if let Some(picture) = picture_for_error.upgrade() {
                        picture.set_visible(false);
                    }
                    break;
                }
            }
        }
    });

    let parent_for_pick = parent.cloned();
    let deliver_for_pick = Rc::clone(&deliver);
    pick_image.connect_clicked(move |_| {
        let deliver = Rc::clone(&deliver_for_pick);
        pick_and_decode(parent_for_pick.as_ref(), move |text| {
            deliver(text);
        });
    });

    let stop_for_close = stop_flag.clone();
    let delivered_for_close = Rc::clone(&delivered);
    dialog.connect_closed(move |_| {
        delivered_for_close.set(true);
        stop_for_close.store(true, Ordering::SeqCst);
    });

    crate::widgets::dialogs::present(&dialog, parent);
}

#[cfg(target_os = "linux")]
struct CameraFrame {
    rgb: Vec<u8>,
    width: u32,
    height: u32,
}

#[cfg(target_os = "linux")]
enum CameraOutcome {
    Matched(String),
    Error(&'static str),
}

#[cfg(target_os = "linux")]
fn capture_loop(
    stop: Arc<AtomicBool>,
    frame_tx: async_channel::Sender<CameraFrame>,
    outcome_tx: async_channel::Sender<CameraOutcome>,
) {
    let Ok(dev) = Device::new(0) else {
        let _ = outcome_tx.send_blocking(CameraOutcome::Error(
            "Couldn’t open the camera. Pick an image instead.",
        ));
        return;
    };

    let mut format = match dev.format() {
        Ok(f) => f,
        Err(_) => {
            let _ = outcome_tx.send_blocking(CameraOutcome::Error(
                "Couldn’t start the camera. Pick an image instead.",
            ));
            return;
        }
    };
    format.fourcc = FourCC::new(b"MJPG");
    let _ = dev.set_format(&format);

    let format = match dev.format() {
        Ok(f) => f,
        Err(_) => {
            let _ = outcome_tx.send_blocking(CameraOutcome::Error(
                "Couldn’t start the camera. Pick an image instead.",
            ));
            return;
        }
    };
    if format.width == 0 || format.height == 0 {
        let _ = outcome_tx.send_blocking(CameraOutcome::Error(
            "Couldn’t start the camera. Pick an image instead.",
        ));
        return;
    }
    if &format.fourcc.repr != b"MJPG" && &format.fourcc.repr != b"YUYV" {
        let _ = outcome_tx.send_blocking(CameraOutcome::Error(
            "Camera format isn’t supported. Pick an image instead.",
        ));
        return;
    }

    let Ok(mut stream) = MmapStream::with_buffers(&dev, Type::VideoCapture, 4) else {
        let _ = outcome_tx.send_blocking(CameraOutcome::Error(
            "Camera is busy or unavailable. Pick an image instead.",
        ));
        return;
    };

    let mut consecutive_errors = 0u32;
    while !stop.load(Ordering::SeqCst) {
        let Ok((buf, _meta)) = stream.next() else {
            consecutive_errors += 1;
            if consecutive_errors >= 25 {
                let _ = outcome_tx.send_blocking(CameraOutcome::Error(
                    "Camera stopped responding. Pick an image instead.",
                ));
                return;
            }
            thread::sleep(Duration::from_millis(40));
            continue;
        };
        consecutive_errors = 0;

        let Some(rgb_image) = decode_frame(buf, format.width, format.height, &format.fourcc.repr)
        else {
            continue;
        };

        let luma = image::imageops::grayscale(&rgb_image);
        let mut prepared = rqrr::PreparedImage::prepare(luma);
        if let Some((_, text)) = prepared
            .detect_grids()
            .into_iter()
            .find_map(|grid| grid.decode().ok())
        {
            let _ = outcome_tx.send_blocking(CameraOutcome::Matched(text));
            return;
        }

        let frame = CameraFrame {
            width: rgb_image.width(),
            height: rgb_image.height(),
            rgb: rgb_image.into_raw(),
        };
        if frame_tx.send_blocking(frame).is_err() {
            return;
        }
    }
}

#[cfg(target_os = "linux")]
fn decode_frame(
    buffer: &[u8],
    width: u32,
    height: u32,
    fourcc: &[u8; 4],
) -> Option<image::RgbImage> {
    if width == 0 || height == 0 {
        return None;
    }
    if fourcc == b"MJPG" {
        let cursor = std::io::Cursor::new(buffer);
        let dynamic = ImageReader::with_format(cursor, image::ImageFormat::Jpeg)
            .decode()
            .ok()?;
        let rgb = dynamic.to_rgb8();
        if rgb.width() == 0 || rgb.height() == 0 {
            return None;
        }
        Some(rgb)
    } else if fourcc == b"YUYV" {
        // YUYV422 fallback: convert pairs to grayscale RGB approximation.
        let w = usize::try_from(width).ok()?;
        let h = usize::try_from(height).ok()?;
        let pixels = w.checked_mul(h)?;
        let needed = pixels.checked_mul(2)?;
        if buffer.len() < needed {
            return None;
        }
        let mut rgb = vec![0u8; pixels.checked_mul(3)?];
        for i in 0..pixels {
            let y = buffer[i * 2];
            rgb[i * 3] = y;
            rgb[i * 3 + 1] = y;
            rgb[i * 3 + 2] = y;
        }
        image::RgbImage::from_raw(width, height, rgb)
    } else {
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn decode_frame_rejects_zero_dimensions_and_unknown_fourcc() {
        assert!(decode_frame(&[0; 16], 0, 2, b"YUYV").is_none());
        assert!(decode_frame(&[0; 16], 2, 0, b"YUYV").is_none());
        assert!(decode_frame(&[0; 16], 2, 2, b"NV12").is_none());
        assert!(decode_frame(&[0; 3], 2, 1, b"YUYV").is_none());

        let rgb = decode_frame(&[10, 128, 200, 128], 2, 1, b"YUYV").expect("valid YUYV frame");
        assert_eq!((rgb.width(), rgb.height()), (2, 1));
        assert_eq!(rgb.as_raw(), &[10, 10, 10, 200, 200, 200]);
    }
}
