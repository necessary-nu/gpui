//! UIKit pasteboard integration supporting plain text (with GPUI metadata)
//! and images across standard and custom UTI representations.

use gpui::{
    ClipboardEntry, ClipboardImagePreferences, ClipboardItem, ClipboardString, Image, ImageFormat,
};
use objc2::{rc::Retained, runtime::AnyObject};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
use objc2_ui_kit::{UIImage, UIPasteboard};
use objc2_uniform_type_identifiers::UTType;

const BUILTIN_IMAGE_TYPES: [(ImageFormat, &str); 9] = [
    (ImageFormat::PNG, "public.png"),
    (ImageFormat::JPEG, "public.jpeg"),
    (ImageFormat::WEBP, "org.webmproject.webp"),
    (ImageFormat::GIF, "com.compuserve.gif"),
    (ImageFormat::SVG, "public.svg-image"),
    (ImageFormat::BMP, "com.microsoft.bmp"),
    (ImageFormat::TIFF, "public.tiff"),
    (ImageFormat::ICO, "com.microsoft.ico"),
    (ImageFormat::PNM, "public.pbm"),
];

const UTF8_PLAIN_TEXT_TYPE: &str = "public.utf8-plain-text";
const TEXT_HASH_TYPE: &str = "dev.gpui.text-hash";
const METADATA_TYPE: &str = "dev.gpui.metadata";
const PRIVATE_IMAGE_TYPE_PREFIX: &str = "dev.gpui.image.";

pub(crate) fn read_general(preferences: &ClipboardImagePreferences) -> Option<ClipboardItem> {
    let pasteboard = UIPasteboard::generalPasteboard();
    if let Some(entry) = read_string(&pasteboard) {
        return Some(ClipboardItem {
            entries: vec![entry],
        });
    }
    read_image(&pasteboard, preferences).map(ClipboardItem::from)
}

pub(crate) fn write_general(item: ClipboardItem) {
    let pasteboard = UIPasteboard::generalPasteboard();
    if let [ClipboardEntry::Image(image)] = item.entries.as_slice() {
        write_image(&pasteboard, image);
        return;
    }

    let mut text: Option<ClipboardString> = None;
    for entry in item.entries {
        if let ClipboardEntry::String(string) = entry {
            if let Some(combined) = &mut text {
                combined.text.push_str(&string.text);
                if combined.metadata.is_none() {
                    combined.metadata = string.metadata;
                }
            } else {
                text = Some(string);
            }
        }
    }

    let Some(string) = text else {
        return;
    };
    write_string(&pasteboard, &string);
}

fn read_string(pasteboard: &UIPasteboard) -> Option<ClipboardEntry> {
    // SAFETY: `UIPasteboard::string` is an Objective-C getter returning an optional NSString.
    let text = unsafe { pasteboard.string() }?.to_string();
    let metadata = pasteboard
        .dataForPasteboardType(&NSString::from_str(TEXT_HASH_TYPE))
        .and_then(|hash_data| {
            let hash_bytes: [u8; 8] = hash_data.to_vec().as_slice().try_into().ok()?;
            if u64::from_be_bytes(hash_bytes) != ClipboardString::text_hash(&text) {
                return None;
            }
            let metadata_data =
                pasteboard.dataForPasteboardType(&NSString::from_str(METADATA_TYPE))?;
            String::from_utf8(metadata_data.to_vec()).ok()
        });

    Some(ClipboardEntry::String(ClipboardString { text, metadata }))
}

fn write_string(pasteboard: &UIPasteboard, string: &ClipboardString) {
    let text_key = NSString::from_str(UTF8_PLAIN_TEXT_TYPE);
    let text_val = NSString::from_str(&string.text);

    if let Some(metadata) = &string.metadata {
        let hash_key = NSString::from_str(TEXT_HASH_TYPE);
        let hash_val = NSData::with_bytes(&ClipboardString::text_hash(&string.text).to_be_bytes());
        let meta_key = NSString::from_str(METADATA_TYPE);
        let meta_val = NSData::with_bytes(metadata.as_bytes());

        let text_obj: &AnyObject = text_val.as_ref();
        let hash_obj: &AnyObject = hash_val.as_ref();
        let meta_obj: &AnyObject = meta_val.as_ref();
        let dict: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(
            &[text_key.as_ref(), hash_key.as_ref(), meta_key.as_ref()] as &[&NSString],
            &[text_obj, hash_obj, meta_obj],
        );
        let items = NSArray::from_retained_slice(&[dict]);
        // SAFETY: `items` contains a valid NSDictionary mapping UTI strings to NSString/NSData.
        unsafe { pasteboard.setItems(&items) };
    } else {
        // SAFETY: `setString` accepts an optional NSString.
        unsafe { pasteboard.setString(Some(&text_val)) };
    }
}

fn read_image(pasteboard: &UIPasteboard, preferences: &ClipboardImagePreferences) -> Option<Image> {
    // SAFETY: `pasteboardTypes` returns an NSArray of UTI strings for the first item.
    let types = unsafe { pasteboard.pasteboardTypes() };
    let mut candidates = types
        .iter()
        .filter_map(|kind| Some((image_format_for_type(&kind)?, kind)))
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(format, _)| preferences.rank(format));

    if let Some(image) = candidates.into_iter().find_map(|(format, kind)| {
        let bytes = pasteboard
            .dataForPasteboardType(&kind)
            .map(|data| data.to_vec())
            .filter(|bytes| !bytes.is_empty())?;
        Some(Image::from_bytes(format, bytes))
    }) {
        return Some(image);
    }

    // Fall back to UIKit's decoded `UIImage` (for example HEIC or system screenshot items).
    // SAFETY: `UIPasteboard::image` returns an optional UIImage.
    let ui_image = unsafe { pasteboard.image() }?;
    let png_data = ui_image.png_representation()?;
    let bytes = png_data.to_vec();
    (!bytes.is_empty()).then(|| Image::from_bytes(ImageFormat::PNG, bytes))
}

fn write_image(pasteboard: &UIPasteboard, image: &Image) {
    let data = NSData::with_bytes(image.bytes());
    let uti = type_for_image_format(&image.format());
    pasteboard.setData_forPasteboardType(&data, &uti);

    // If the bytes decode as a UIImage (PNG/JPEG/GIF/WebP/etc.), also make sure
    // standard UIKit apps expecting `pasteboard.image` can read it.
    if let Some(ui_image) = UIImage::imageWithData(&data) {
        let data_obj: &AnyObject = data.as_ref();
        let img_obj: &AnyObject = ui_image.as_ref();
        let png_key = NSString::from_str("public.png");
        let item: Retained<NSDictionary<NSString, AnyObject>> = if uti.to_string() == "public.png" {
            NSDictionary::from_slices(&[uti.as_ref()] as &[&NSString], &[data_obj])
        } else {
            NSDictionary::from_slices(
                &[uti.as_ref(), png_key.as_ref()] as &[&NSString],
                &[data_obj, img_obj],
            )
        };
        let items = NSArray::from_retained_slice(&[item]);
        // SAFETY: `items` contains valid pasteboard UTI-to-value entries.
        unsafe { pasteboard.setItems(&items) };
    }
}

fn image_format_for_type(kind: &NSString) -> Option<ImageFormat> {
    let kind_str = kind.to_string();
    if let Some((format, _)) = BUILTIN_IMAGE_TYPES.iter().find(|(_, uti)| *uti == kind_str) {
        return Some(format.clone());
    }
    if let Some(rest) = kind_str.strip_prefix(PRIVATE_IMAGE_TYPE_PREFIX)
        && !rest.is_empty()
    {
        return ImageFormat::from_mime_type(&rest.replace('.', "/"));
    }
    let ut_type = UTType::typeWithIdentifier(kind)?;
    let mime = ut_type.preferredMIMEType()?.to_string();
    mime.starts_with("image/")
        .then(|| ImageFormat::from_mime_type(&mime))
        .flatten()
}

fn type_for_image_format(format: &ImageFormat) -> Retained<NSString> {
    if let Some((_, uti)) = BUILTIN_IMAGE_TYPES
        .iter()
        .find(|(known, _)| known == format)
    {
        return NSString::from_str(uti);
    }
    if let Some(ut_type) = UTType::typeWithMIMEType(&NSString::from_str(format.mime_type())) {
        return ut_type.identifier();
    }
    let sanitized = format.mime_type().replace('/', ".");
    NSString::from_str(&format!("{PRIVATE_IMAGE_TYPE_PREFIX}{sanitized}"))
}
