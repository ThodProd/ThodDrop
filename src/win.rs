use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub mod protected {
    use super::*;
    use serde::{Deserialize, Deserializer, Serializer, de, ser};

    pub fn serialize<S: Serializer>(
        secret: &str,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let bytes = transform(secret.as_bytes(), true).map_err(ser::Error::custom)?;
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<String, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let bytes = STANDARD.decode(encoded).map_err(de::Error::custom)?;
        let plaintext = transform(&bytes, false).map_err(de::Error::custom)?;
        String::from_utf8(plaintext).map_err(de::Error::custom)
    }

    #[cfg(windows)]
    fn transform(bytes: &[u8], encrypt: bool) -> std::io::Result<Vec<u8>> {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::Cryptography::{
                CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
            },
        };
        let input = CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        // DPAPI reads the input and gives ownership of the output buffer to the caller.
        unsafe {
            let ok = if encrypt {
                CryptProtectData(
                    &input,
                    null(),
                    null(),
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let value = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData.cast());
            Ok(value)
        }
    }
}

pub fn data_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("THODHUB_DATA_DIR") {
        return path.into();
    }
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
        .join("ThodHUB")
        .join("Data")
        .join("thoddrop")
}

pub const APP_ID: &str = "ThodProd.ThodDrop";
pub const PROTOCOL: &str = "thoddrop";

#[derive(Clone, Debug)]
pub struct Notification {
    pub id: uuid::Uuid,
    pub sender: String,
    pub name: String,
    pub text: Option<String>,
}

impl Notification {
    pub fn from_item(item: &crate::model::Item) -> Self {
        Self {
            id: item.id,
            sender: item.sender.clone(),
            name: item.name.clone(),
            text: item.text.clone(),
        }
    }

    fn summary(&self) -> String {
        if let Some(text) = &self.text {
            let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut short = line.chars().take(120).collect::<String>();
            if line.chars().count() > 120 {
                short.push('…');
            }
            if short.is_empty() {
                "Текст".into()
            } else {
                short
            }
        } else if self.name.is_empty() {
            "Файл".into()
        } else {
            self.name.clone()
        }
    }
}

/// Registers the app identity and the `thoddrop://` protocol used by toast clicks.
#[cfg(windows)]
pub fn register_app(root: &Path) -> Result<()> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let exe = std::env::current_exe()?;
    let runtime = root.join("runtime");
    std::fs::create_dir_all(&runtime)?;
    let icon = runtime.join("thoddrop-icon.png");
    if !icon.is_file() {
        std::fs::write(&icon, include_bytes!("../web/icon-192.png"))?;
    }
    let stored = runtime.join("hub-path.txt");
    let hub = std::env::var_os("THODHUB_LAUNCHER")
        .map(PathBuf::from)
        .filter(|path| path.is_file());
    if let Some(path) = &hub {
        let _ = std::fs::write(&stored, path.to_string_lossy().as_bytes());
    }
    let hub = hub
        .or_else(|| {
            std::fs::read_to_string(&stored)
                .ok()
                .map(PathBuf::from)
                .filter(|path| path.is_file())
        })
        .or_else(|| {
            let candidate = exe.ancestors().nth(4)?.join("ThodHUB.exe");
            candidate.is_file().then_some(candidate)
        });
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (app, _) = hkcu.create_subkey(format!(r"Software\Classes\AppUserModelId\{APP_ID}"))?;
    app.set_value("DisplayName", &"ThodDrop")?;
    app.set_value("IconUri", &icon.to_string_lossy().to_string())?;
    app.set_value("ShowInSettings", &1u32)?;
    let (protocol, _) = hkcu.create_subkey(format!(r"Software\Classes\{PROTOCOL}"))?;
    protocol.set_value("", &"URL:ThodDrop protocol")?;
    protocol.set_value("URL Protocol", &"")?;
    let (command, _) =
        hkcu.create_subkey(format!(r"Software\Classes\{PROTOCOL}\shell\open\command"))?;
    let hub = hub
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_default();
    command.set_value(
        "",
        &format!(
            "\"{}\" --notification-open \"{}\" \"{}\" \"%1\"",
            exe.display(),
            root.display(),
            hub
        ),
    )?;
    Ok(())
}

#[cfg(not(windows))]
pub fn register_app(_root: &Path) -> Result<()> {
    Ok(())
}

/// Handles `thoddrop://inbox/<id>`: remembers the message and brings the Hub forward.
pub fn notification_open(root: &Path, hub: &Path, uri: &str) -> Result<()> {
    if let Some(id) = notification_id(uri) {
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime)?;
        crate::model::write(
            &runtime.join("notification.json"),
            &serde_json::json!({"id": id.to_string(), "time": crate::model::instant()}),
        )?;
    }
    let launcher = if hub.is_file() {
        hub.to_path_buf()
    } else {
        std::fs::read_to_string(root.join("runtime").join("hub-path.txt"))
            .ok()
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .or_else(|| {
                std::env::var_os("THODHUB_LAUNCHER")
                    .map(PathBuf::from)
                    .filter(|path| path.is_file())
            })
            .context("Не найден ThodHUB для открытия уведомления.")?
    };
    Command::new(launcher)
        .arg("--launch")
        .arg("thoddrop")
        .spawn()
        .context("Не удалось открыть ThodHUB.")?;
    Ok(())
}

fn notification_id(uri: &str) -> Option<uuid::Uuid> {
    let rest = uri.strip_prefix("thoddrop://inbox/")?;
    rest.split(['/', '?', '#']).next()?.parse().ok()
}

/// Reads and clears the message highlighted by the last notification click.
pub fn take_notification(root: &Path) -> serde_json::Value {
    let path = root.join("runtime").join("notification.json");
    let value = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let _ = std::fs::remove_file(&path);
    value.unwrap_or(serde_json::Value::Null)
}

#[cfg(windows)]
pub fn autostart(root: &Path, enabled: bool) -> Result<()> {
    use winreg::{
        RegKey,
        enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE},
    };
    let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        KEY_QUERY_VALUE | KEY_SET_VALUE,
    )?;
    if enabled {
        let app = std::env::current_exe()?;
        let value = format!(
            "\"{}\" --start-background --data \"{}\"",
            app.display(),
            root.display()
        );
        key.set_value("ThodDrop.Rust", &value)?;
    } else if let Err(err) = key.delete_value("ThodDrop.Rust")
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err.into());
    }
    Ok(())
}

#[cfg(windows)]
pub fn autostart_enabled() -> Result<bool> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")?;
    match key.get_value::<String, _>("ThodDrop.Rust") {
        Ok(command) => Ok(!command.is_empty()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub fn save_autostart(root: &Path, config: &mut crate::model::Config, enabled: bool) -> Result<()> {
    autostart(root, enabled)?;
    if config.autostart != enabled {
        let mut updated = config.clone();
        updated.autostart = enabled;
        if let Err(error) = crate::model::write(&root.join("network-v2.json"), &updated) {
            autostart(root, config.autostart).context("Не удалось восстановить автозапуск.")?;
            return Err(error);
        }
        *config = updated;
    }
    Ok(())
}

pub fn spawn_daemon(root: &Path) -> Result<()> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("runtime").join("server.log"))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--daemon", "--data"])
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::{
            Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation},
            System::Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            },
        };
        // The independent daemon must not hold the Hub's JSON-RPC pipes open.
        for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            unsafe {
                let handle = GetStdHandle(stream);
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
        command.creation_flags(0x08000000 | 0x00000200);
    }
    command.spawn()?;
    Ok(())
}

pub async fn notifications(mut receiver: tokio::sync::mpsc::Receiver<Notification>) {
    while let Some(mut latest) = receiver.recv().await {
        let mut count = 1usize;
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        while let Ok(next) = receiver.try_recv() {
            count += 1;
            latest = next;
        }
        let _ = tokio::task::spawn_blocking(move || notify(latest, count)).await;
    }
}

fn notify(notification: Notification, count: usize) {
    #[cfg(windows)]
    {
        use windows::{
            Data::Xml::Dom::XmlDocument,
            UI::Notifications::{ToastNotification, ToastNotificationManager},
            core::HSTRING,
        };
        let title = if count == 1 {
            notification.sender.clone()
        } else {
            "Новые передачи".to_string()
        };
        let body = if count == 1 {
            notification.summary()
        } else {
            format!(
                "{count} новых передач. Последняя — {}",
                notification.summary()
            )
        };
        let launch = format!("{}://inbox/{}", PROTOCOL, notification.id);
        let xml = format!(
            "<toast activationType=\"protocol\" launch=\"{}\"><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
            escape_xml(&launch),
            escape_xml(&title),
            escape_xml(&body)
        );
        let result = (|| -> windows::core::Result<()> {
            let document = XmlDocument::new()?;
            document.LoadXml(&HSTRING::from(xml))?;
            let toast = ToastNotification::CreateToastNotification(&document)?;
            let notifier =
                ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?;
            notifier.Show(&toast)
        })();
        if let Err(error) = result {
            eprintln!("Уведомление Windows: {error}");
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (notification, count);
    }
}

fn escape_xml(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '&' => "&amp;".to_string(),
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            '"' => "&quot;".to_string(),
            '\'' => "&apos;".to_string(),
            character => character.to_string(),
        })
        .collect()
}

pub fn reveal(path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!("Файл перемещён или удалён.")
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()?;
    }
    Ok(())
}

pub fn copy_path(path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!("Файл перемещён или удалён.")
    }
    arboard::Clipboard::new()?.set().file_list(&[path])?;
    Ok(())
}

fn decode_image(path: &Path) -> Result<image::DynamicImage> {
    use image::ImageDecoder;
    let decoded = (|| -> Result<image::DynamicImage> {
        let mut reader = image::ImageReader::open(path)?.with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16384);
        limits.max_image_height = Some(16384);
        limits.max_alloc = Some(256 * 1024 * 1024);
        reader.limits(limits);
        let mut decoder = reader.into_decoder()?;
        let (width, height) = decoder.dimensions();
        check_image_size(width, height)?;
        let orientation = decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms);
        let mut bitmap = image::DynamicImage::from_decoder(decoder)?;
        bitmap.apply_orientation(orientation);
        Ok(bitmap)
    })();
    #[cfg(windows)]
    let decoded = decoded.or_else(|_| decode_windows_image(path));
    decoded.context(
        "Не удалось открыть изображение. Для HEIC может потребоваться кодек Windows HEIF/HEVC.",
    )
}

fn check_image_size(width: u32, height: u32) -> Result<()> {
    anyhow::ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 64_000_000,
        "Изображение слишком большое для просмотра."
    );
    Ok(())
}

#[cfg(windows)]
fn decode_windows_image(path: &Path) -> Result<image::DynamicImage> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::{
            Foundation::GENERIC_READ,
            Graphics::Imaging::*,
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
        },
        core::PCWSTR,
    };
    struct ComApartment;
    impl Drop for ComApartment {
        fn drop(&mut self) {
            // The matching initialization ran on this thread.
            unsafe { CoUninitialize() };
        }
    }
    let wide = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    // COM interfaces stay on this thread and are dropped before the apartment.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let _apartment = ComApartment;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = factory.CreateDecoderFromFilename(
            PCWSTR(wide.as_ptr()),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        check_image_size(width, height)?;
        let converter = factory.CreateFormatConverter()?;
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppRGBA,
            WICBitmapDitherTypeNone,
            None::<&IWICPalette>,
            0.0,
            WICBitmapPaletteTypeCustom,
        )?;
        let mut pixels = vec![0; (width * height * 4) as usize];
        converter.CopyPixels(std::ptr::null(), width * 4, &mut pixels)?;
        let bitmap = image::RgbaImage::from_raw(width, height, pixels)
            .context("Недоступны пиксели изображения.")?;
        Ok(image::DynamicImage::ImageRgba8(bitmap))
    }
}

pub fn preview_image(path: &Path, full: bool) -> Result<(&'static str, Vec<u8>)> {
    let bitmap = decode_image(path)?;
    let bitmap = if full && bitmap.width().max(bitmap.height()) > 1920 {
        bitmap.resize(1920, 1920, image::imageops::FilterType::Triangle)
    } else if !full && (bitmap.width() > 320 || bitmap.height() > 220) {
        bitmap.thumbnail(320, 220)
    } else {
        bitmap
    };
    let mut output = std::io::Cursor::new(Vec::new());
    if bitmap.color().has_alpha() && bitmap.to_rgba8().pixels().any(|pixel| pixel[3] != 255) {
        bitmap.write_to(&mut output, image::ImageFormat::Png)?;
        // Base64 is carried over the Hub worker's 8 MiB JSON-RPC line limit.
        if output.get_ref().len() > 5 * 1024 * 1024 {
            output = std::io::Cursor::new(Vec::new());
            bitmap
                .thumbnail(1024, 1024)
                .write_to(&mut output, image::ImageFormat::Png)?;
        }
        Ok(("image/png", output.into_inner()))
    } else {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 88)
            .encode_image(&bitmap.into_rgb8())?;
        Ok(("image/jpeg", output.into_inner()))
    }
}

pub fn image_url(path: &Path, full: bool) -> Result<String> {
    let (mime, bytes) = preview_image(path, full)?;
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

pub fn copy_image(path: &Path) -> Result<()> {
    let rgba = decode_image(path)?.into_rgba8();
    arboard::Clipboard::new()?.set_image(arboard::ImageData {
        width: rgba.width() as usize,
        height: rgba.height() as usize,
        bytes: rgba.into_raw().into(),
    })?;
    Ok(())
}
