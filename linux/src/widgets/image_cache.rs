use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{LazyLock, Mutex};
use std::thread;

use base64::Engine;
use gtk::gdk;
use gtk::glib;
use gtk::glib::object::ObjectType;
use gtk::prelude::{ObjectExt, WidgetExt};
use iris_chat_core::{image_load_urls, AttachmentDownloadResult, PreferencesSnapshot};

const MAX_HTTP_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_CACHED_IMAGES: usize = 160;
const MAX_CACHED_TOTAL_BYTES: usize = 24 * 1024 * 1024;
const MAX_IMAGE_REDIRECTS: usize = 10;
const IMAGE_FETCH_WORKERS: usize = 2;

struct ImageFetchJob {
    url: String,
    allow_cross_origin_redirects: bool,
    tx: async_channel::Sender<Option<Vec<u8>>>,
}

static IMAGE_FETCH_QUEUE: LazyLock<async_channel::Sender<ImageFetchJob>> = LazyLock::new(|| {
    let (tx, rx) = async_channel::unbounded::<ImageFetchJob>();
    for index in 0..IMAGE_FETCH_WORKERS {
        let worker_rx = rx.clone();
        let _ = thread::Builder::new()
            .name(format!("iris-img-fetch-{index}"))
            .spawn(move || {
                while let Ok(job) = worker_rx.recv_blocking() {
                    let bytes = load_image_bytes(
                        &job.url,
                        job.allow_cross_origin_redirects,
                        iris_chat_core::download_hashtree_attachment,
                    );
                    let _ = job.tx.send_blocking(bytes);
                }
            });
    }
    tx
});

static HTTP_CLIENT_FOLLOW: LazyLock<Option<reqwest::blocking::Client>> = LazyLock::new(|| {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::limited(MAX_IMAGE_REDIRECTS))
        .build()
        .ok()
});

static HTTP_CLIENT_NO_REDIRECT: LazyLock<Option<reqwest::blocking::Client>> = LazyLock::new(|| {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
});

static BYTES_CACHE: LazyLock<Mutex<HashMap<String, Vec<u8>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

type TextureLoadCallback = Box<dyn FnOnce(gdk::Texture) + 'static>;

type ImageLoadCallback = Box<dyn FnOnce(Option<&[u8]>) + 'static>;

thread_local! {
    static GENERATION: Cell<u64> = const { Cell::new(0) };
    static NEXT_REQUEST: Cell<u64> = const { Cell::new(0) };
    static TARGET_REQUESTS: RefCell<HashMap<usize, u64>> = RefCell::new(HashMap::new());
    static WAITERS: RefCell<HashMap<String, Vec<ImageLoadCallback>>> = RefCell::new(HashMap::new());
    static TEXTURES: RefCell<HashMap<String, gdk::Texture>> = RefCell::new(HashMap::new());
}

fn register_target_request<W: WidgetExt + ObjectType>(widget: &W) -> (usize, u64) {
    let key = widget.as_ptr() as usize;
    let (request_id, first) = next_target_request(key);
    if first {
        widget.connect_destroy(move |_| {
            clear_target_request(key);
        });
    }
    (key, request_id)
}

fn next_target_request(key: usize) -> (u64, bool) {
    let request_id = NEXT_REQUEST.with(|next| {
        let id = next.get().wrapping_add(1);
        next.set(id);
        id
    });
    let first = TARGET_REQUESTS.with(|map| map.borrow_mut().insert(key, request_id).is_none());
    (request_id, first)
}

fn target_request_is_current(key: usize, request_id: u64) -> bool {
    TARGET_REQUESTS.with(|map| map.borrow().get(&key).copied() == Some(request_id))
}

fn clear_target_request(key: usize) {
    TARGET_REQUESTS.with(|map| {
        map.borrow_mut().remove(&key);
    });
}

/// Called on the GTK thread when the current account is removed.
pub fn clear() {
    GENERATION.with(|generation| generation.set(generation.get().wrapping_add(1)));
    BYTES_CACHE.lock().unwrap().clear();
    IN_FLIGHT.lock().unwrap().clear();
    WAITERS.with(|waiters| waiters.borrow_mut().clear());
    TEXTURES.with(|textures| textures.borrow_mut().clear());
}

pub fn fetch_into_picture(
    picture: &gtk::Picture,
    original: &str,
    urls: &[String],
    preferences: &PreferencesSnapshot,
) {
    let (key, request_id) = register_target_request(picture);
    let picture = picture.downgrade();
    let current = picture.clone();
    fetch_texture(
        urls.to_vec(),
        original_redirect_source(original, preferences),
        Box::new(move |texture| {
            if target_request_is_current(key, request_id) {
                if let Some(picture) = picture.upgrade() {
                    picture.set_paintable(Some(&texture));
                }
            }
        }),
        Rc::new(move || current.upgrade().is_some() && target_request_is_current(key, request_id)),
    );
}

pub fn prefetch(original: &str, urls: &[String], preferences: &PreferencesSnapshot) {
    fetch_texture(
        urls.to_vec(),
        original_redirect_source(original, preferences),
        Box::new(|_| {}),
        Rc::new(|| true),
    );
}

pub fn fetch_proxied_into_avatar(
    avatar: &adw::Avatar,
    url: &str,
    preferences: &PreferencesSnapshot,
    size: u32,
) {
    let (key, request_id) = register_target_request(avatar);
    let urls = image_load_urls(
        url.to_string(),
        preferences.clone(),
        Some(size),
        Some(size),
        true,
    );
    let avatar = avatar.downgrade();
    let current = avatar.clone();
    fetch_texture(
        urls,
        original_redirect_source(url, preferences),
        Box::new(move |texture| {
            if target_request_is_current(key, request_id) {
                if let Some(avatar) = avatar.upgrade() {
                    avatar.set_custom_image(Some(&texture));
                }
            }
        }),
        Rc::new(move || current.upgrade().is_some() && target_request_is_current(key, request_id)),
    );
}

fn original_redirect_source(original: &str, preferences: &PreferencesSnapshot) -> Option<String> {
    (!preferences.image_proxy_enabled || preferences.image_proxy_fallback_enabled)
        .then(|| original.to_string())
}

fn fetch_texture(
    urls: Vec<String>,
    original: Option<String>,
    on_loaded: TextureLoadCallback,
    is_current: Rc<dyn Fn() -> bool>,
) {
    if !is_current() {
        return;
    }
    let mut candidates = urls.into_iter();
    let Some(url) = candidates.next() else {
        return;
    };
    if let Some(texture) = cached_texture(&url) {
        on_loaded(texture);
        return;
    }
    let url_owned = url.clone();
    fetch_bytes(
        &url,
        original.as_deref() == Some(url.as_str()),
        move |bytes| {
            if !is_current() {
                return;
            }
            let texture =
                bytes.and_then(|bytes| gdk::Texture::from_bytes(&glib::Bytes::from(bytes)).ok());
            if let Some(texture) = texture {
                cache_texture(&url_owned, &texture);
                on_loaded(texture);
            } else {
                BYTES_CACHE.lock().unwrap().remove(&url_owned);
                fetch_texture(candidates.collect(), original, on_loaded, is_current);
            }
        },
    );
}

fn cached_texture(url: &str) -> Option<gdk::Texture> {
    TEXTURES.with(|textures| textures.borrow().get(url).cloned())
}

fn cache_texture(url: &str, texture: &gdk::Texture) {
    TEXTURES.with(|textures| {
        let mut map = textures.borrow_mut();
        if map.len() >= MAX_CACHED_IMAGES && !map.contains_key(url) {
            map.clear();
        }
        map.insert(url.to_string(), texture.clone());
    });
}

fn fetch_bytes<F>(url: &str, allow_cross_origin_redirects: bool, on_loaded: F)
where
    F: FnOnce(Option<&[u8]>) + 'static,
{
    if url.is_empty() {
        on_loaded(None);
        return;
    }

    let cached_bytes = BYTES_CACHE.lock().unwrap().get(url).cloned();
    if let Some(bytes) = cached_bytes {
        on_loaded(Some(&bytes));
        return;
    }

    let url_owned = url.to_string();
    let should_start = {
        let mut in_flight = IN_FLIGHT.lock().unwrap();
        in_flight.insert(url_owned.clone())
    };

    WAITERS.with(|waiters| {
        waiters
            .borrow_mut()
            .entry(url_owned.clone())
            .or_default()
            .push(Box::new(on_loaded));
    });

    if !should_start {
        return;
    }

    let (tx, rx) = async_channel::bounded::<Option<Vec<u8>>>(1);
    let _ = IMAGE_FETCH_QUEUE.send_blocking(ImageFetchJob {
        url: url_owned.clone(),
        allow_cross_origin_redirects,
        tx,
    });

    let generation = GENERATION.with(Cell::get);
    let url_for_main = url_owned;
    glib::MainContext::default().spawn_local(async move {
        let bytes = rx.recv().await.ok().flatten();
        complete_fetch(url_for_main, generation, bytes);
    });
}

fn load_image_bytes(
    url: &str,
    allow_cross_origin_redirects: bool,
    download_hashtree: impl FnOnce(String) -> AttachmentDownloadResult,
) -> Option<Vec<u8>> {
    let url = url.trim();
    // Uploaded images and profile pictures use encrypted, content-addressed
    // links. Their bytes must be resolved and decrypted by core, not HTTP.
    if let Some(path) = url
        .strip_prefix("htree://")
        .or_else(|| url.strip_prefix("nhash://"))
    {
        let nhash = path.split('/').next().filter(|hash| !hash.is_empty())?;
        let encoded = download_hashtree(nhash.to_string()).data_base64?;
        return base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok();
    }

    let response = if allow_cross_origin_redirects {
        HTTP_CLIENT_FOLLOW.as_ref()?.get(url).send().ok()?
    } else {
        let client = HTTP_CLIENT_NO_REDIRECT.as_ref()?;
        let mut current_url = reqwest::Url::parse(url).ok()?;
        let initial_origin = current_url.origin();
        let mut hops = 0;
        loop {
            let response = client.get(current_url.clone()).send().ok()?;
            if response.status().is_redirection() {
                if hops >= MAX_IMAGE_REDIRECTS {
                    return None;
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())?;
                let next_url = current_url.join(location).ok()?;
                if next_url.origin() != initial_origin {
                    return None;
                }
                current_url = next_url;
                hops += 1;
                continue;
            }
            break response;
        }
    };
    let response = response.error_for_status().ok()?;
    {
        use std::io::Read;
        if response
            .content_length()
            .is_some_and(|len| len > MAX_HTTP_IMAGE_BYTES as u64)
        {
            return None;
        }
        let mut buf = Vec::new();
        let mut limited = response.take((MAX_HTTP_IMAGE_BYTES + 1) as u64);
        limited.read_to_end(&mut buf).ok()?;
        (buf.len() <= MAX_HTTP_IMAGE_BYTES).then_some(buf)
    }
}

fn complete_fetch(url_for_main: String, generation: u64, bytes: Option<Vec<u8>>) {
    // An old response must not populate the new account's cache, remove its
    // in-flight request, or invoke its callbacks for the same URL.
    if GENERATION.with(Cell::get) != generation {
        return;
    }
    if let Some(bytes) = &bytes {
        if bytes.len() <= MAX_CACHED_TOTAL_BYTES {
            let mut cache = BYTES_CACHE.lock().unwrap();
            let current_bytes: usize = cache.values().map(Vec::len).sum();
            if cache.len() >= MAX_CACHED_IMAGES
                || current_bytes.saturating_add(bytes.len()) > MAX_CACHED_TOTAL_BYTES
            {
                cache.clear();
            }
            cache.insert(url_for_main.clone(), bytes.clone());
        }
    }
    IN_FLIGHT.lock().unwrap().remove(&url_for_main);
    let callbacks = WAITERS.with(|waiters| {
        waiters
            .borrow_mut()
            .remove(&url_for_main)
            .unwrap_or_default()
    });
    for callback in callbacks {
        callback(bytes.as_deref());
    }
}

#[cfg(test)]
#[path = "image_cache_tests.rs"]
mod tests;
