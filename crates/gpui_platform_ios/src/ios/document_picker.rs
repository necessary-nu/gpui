//! UIKit document pickers (`UIDocumentPickerViewController`), share sheet
//! (`UIActivityViewController`), and native alerts (`UIAlertController`).

use anyhow::{Result, anyhow};
use block2::RcBlock;
use futures::channel::oneshot;
use gpui::{PathPromptOptions, PromptButton, PromptLevel};
use gpui_platform_apple::main_thread_marker;
use objc2::{
    DefinedClass, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSObject, NSObjectProtocol, NSString, NSURL};
use objc2_ui_kit::{
    UIActivityViewController, UIAlertAction, UIAlertActionStyle, UIAlertController,
    UIAlertControllerStyle, UIDocumentPickerDelegate, UIDocumentPickerViewController,
    UIPopoverArrowDirection, UIViewController,
};
use objc2_uniform_type_identifiers::{UTType, UTTypeFolder, UTTypeItem};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    ptr::NonNull,
    rc::Rc,
};

enum PickerOutcome {
    Paths(oneshot::Sender<Result<Option<Vec<PathBuf>>>>),
    NewPath {
        sender: oneshot::Sender<Result<Option<PathBuf>>>,
        placeholder: PathBuf,
    },
}

struct DocumentPickerIvars {
    outcome: RefCell<Option<PickerOutcome>>,
    /// Keeps the delegate alive until UIKit calls a completion delegate method,
    /// because `UIDocumentPickerViewController.delegate` is weak.
    self_retain: RefCell<Option<Retained<DocumentPickerDelegate>>>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "GPUIIosDocumentPickerDelegate"]
    #[ivars = DocumentPickerIvars]
    struct DocumentPickerDelegate;

    unsafe impl NSObjectProtocol for DocumentPickerDelegate {}

    unsafe impl UIDocumentPickerDelegate for DocumentPickerDelegate {
        #[unsafe(method(documentPicker:didPickDocumentsAtURLs:))]
        fn did_pick_documents(
            &self,
            _controller: &UIDocumentPickerViewController,
            urls: &NSArray<NSURL>,
        ) {
            let paths: Vec<PathBuf> = urls
                .iter()
                .filter_map(|url| url.path().map(|path| PathBuf::from(path.to_string())))
                .collect();
            self.finish(Some(paths));
        }

        #[unsafe(method(documentPickerWasCancelled:))]
        fn was_cancelled(&self, _controller: &UIDocumentPickerViewController) {
            self.finish(None);
        }
    }
);

impl DocumentPickerDelegate {
    fn new(outcome: PickerOutcome) -> Retained<Self> {
        let mtm = main_thread_marker().expect("UIKit requires the main thread");
        let this = Self::alloc(mtm).set_ivars(DocumentPickerIvars {
            outcome: RefCell::new(Some(outcome)),
            self_retain: RefCell::new(None),
        });
        // SAFETY: `NSObject::init` is the designated initializer.
        let delegate: Retained<Self> = unsafe { msg_send![super(this), init] };
        *delegate.ivars().self_retain.borrow_mut() = Some(delegate.clone());
        delegate
    }

    fn finish(&self, picked: Option<Vec<PathBuf>>) {
        let outcome = self.ivars().outcome.borrow_mut().take();
        // Release self-retention after taking the outcome so the delegate deallocates
        // once UIKit returns from this callback.
        let _keep_alive = self.ivars().self_retain.borrow_mut().take();
        let Some(outcome) = outcome else {
            return;
        };
        match outcome {
            PickerOutcome::Paths(tx) => {
                let _ = tx.send(Ok(picked));
            }
            PickerOutcome::NewPath {
                sender,
                placeholder,
            } => {
                let _ = std::fs::remove_file(&placeholder);
                let path = picked.and_then(|mut paths| paths.drain(..).next());
                let _ = sender.send(Ok(path));
            }
        }
    }
}

/// Presents a `UIDocumentPickerViewController` to open files and/or directories.
pub(crate) fn prompt_for_paths(
    presenter: Option<&UIViewController>,
    options: PathPromptOptions,
) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
    let (tx, rx) = oneshot::channel();
    let Some(presenter) = presenter else {
        let _ = tx.send(Err(anyhow!(
            "No view controller available to present document picker"
        )));
        return rx;
    };
    let Some(mtm) = main_thread_marker() else {
        let _ = tx.send(Err(anyhow!(
            "Document picker must be presented on the main thread"
        )));
        return rx;
    };

    // SAFETY: `UTTypeFolder` and `UTTypeItem` are immutable system constants.
    let (folder_type, item_type) = unsafe { (UTTypeFolder, UTTypeItem) };
    let content_types: Retained<NSArray<UTType>> = if options.directories && !options.files {
        NSArray::from_slice(&[folder_type])
    } else if options.directories && options.files {
        NSArray::from_slice(&[item_type, folder_type])
    } else {
        NSArray::from_slice(&[item_type])
    };

    let picker = UIDocumentPickerViewController::initForOpeningContentTypes_asCopy(
        UIDocumentPickerViewController::alloc(mtm),
        &content_types,
        false,
    );
    picker.setAllowsMultipleSelection(options.multiple);
    if let Some(dir) = &options.starting_directory
        && let Some(dir_str) = dir.to_str()
    {
        let url = NSURL::fileURLWithPath(&NSString::from_str(dir_str));
        picker.setDirectoryURL(Some(&url));
    }

    let delegate = DocumentPickerDelegate::new(PickerOutcome::Paths(tx));
    picker.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    presenter.presentViewController_animated_completion(&picker, true, None);
    rx
}

/// Presents a `UIDocumentPickerViewController` in export mode to select a save destination.
pub(crate) fn prompt_for_new_path(
    presenter: Option<&UIViewController>,
    directory: &Path,
    suggested_name: Option<&str>,
) -> oneshot::Receiver<Result<Option<PathBuf>>> {
    let (tx, rx) = oneshot::channel();
    let Some(presenter) = presenter else {
        let _ = tx.send(Err(anyhow!(
            "No view controller available to present save dialog"
        )));
        return rx;
    };
    let Some(mtm) = main_thread_marker() else {
        let _ = tx.send(Err(anyhow!(
            "Save dialog must be presented on the main thread"
        )));
        return rx;
    };

    let filename = suggested_name
        .filter(|name| !name.is_empty())
        .unwrap_or("Untitled");
    let placeholder_dir =
        std::env::temp_dir().join(format!("gpui-export-{}", uuid::Uuid::new_v4()));
    if let Err(error) = std::fs::create_dir_all(&placeholder_dir) {
        let _ = tx.send(Err(error.into()));
        return rx;
    }
    let placeholder = placeholder_dir.join(filename);
    if let Err(error) = std::fs::write(&placeholder, b"") {
        let _ = tx.send(Err(error.into()));
        return rx;
    }
    let Some(placeholder_str) = placeholder.to_str() else {
        let _ = std::fs::remove_file(&placeholder);
        let _ = tx.send(Err(anyhow!("Temporary export path is not valid UTF-8")));
        return rx;
    };

    let url = NSURL::fileURLWithPath(&NSString::from_str(placeholder_str));
    let urls = NSArray::from_retained_slice(&[url]);
    let picker = UIDocumentPickerViewController::initForExportingURLs_asCopy(
        UIDocumentPickerViewController::alloc(mtm),
        &urls,
        true,
    );
    if let Some(dir_str) = directory.to_str()
        && directory.is_dir()
    {
        let dir_url = NSURL::fileURLWithPath(&NSString::from_str(dir_str));
        picker.setDirectoryURL(Some(&dir_url));
    }

    let delegate = DocumentPickerDelegate::new(PickerOutcome::NewPath {
        sender: tx,
        placeholder,
    });
    picker.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    presenter.presentViewController_animated_completion(&picker, true, None);
    rx
}

/// Presents a `UIActivityViewController` share sheet for `path`.
pub(crate) fn present_share_sheet(presenter: &UIViewController, path: &Path) {
    let Some(mtm) = main_thread_marker() else {
        return;
    };
    let Some(path_str) = path.to_str() else {
        log::error!("GPUI iOS: Cannot share non-UTF-8 path: {}", path.display());
        return;
    };
    let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
    let url_obj: &AnyObject = url.as_ref();
    let items: Retained<NSArray<AnyObject>> = NSArray::from_slice(&[url_obj]);

    // SAFETY: `items` is an NSArray containing a valid NSURL share item.
    let controller = unsafe {
        UIActivityViewController::initWithActivityItems_applicationActivities(
            UIActivityViewController::alloc(mtm),
            &items,
            None,
        )
    };

    // On iPad, `UIActivityViewController` requires a popover anchor or UIKit throws an exception.
    if let Some(popover) = controller.popoverPresentationController()
        && let Some(source_view) = presenter.view()
    {
        let bounds = source_view.bounds();
        let center = CGRect::new(
            CGPoint::new(bounds.size.width * 0.5, bounds.size.height * 0.5),
            CGSize::new(1.0, 1.0),
        );
        popover.setSourceView(Some(&source_view));
        popover.setSourceRect(center);
        popover.setPermittedArrowDirections(UIPopoverArrowDirection::empty());
    }

    presenter.presentViewController_animated_completion(&controller, true, None);
}

/// Presents a native `UIAlertController` for [`gpui::PlatformWindow::prompt`].
pub(crate) fn present_alert(
    presenter: &UIViewController,
    _level: PromptLevel,
    msg: &str,
    detail: Option<&str>,
    answers: &[PromptButton],
) -> oneshot::Receiver<usize> {
    let (tx, rx) = oneshot::channel();
    let Some(mtm) = main_thread_marker() else {
        return rx;
    };

    let title = NSString::from_str(msg);
    let message = detail.map(NSString::from_str);
    let alert = UIAlertController::alertControllerWithTitle_message_preferredStyle(
        Some(&title),
        message.as_deref(),
        UIAlertControllerStyle::Alert,
        mtm,
    );

    let sender = Rc::new(RefCell::new(Some(tx)));
    for (ix, button) in answers.iter().enumerate() {
        let style = if button.is_cancel() {
            UIAlertActionStyle::Cancel
        } else {
            UIAlertActionStyle::Default
        };
        let label = NSString::from_str(button.label());
        let sender = sender.clone();
        let handler = RcBlock::new(move |_action: NonNull<UIAlertAction>| {
            if let Some(tx) = sender.borrow_mut().take() {
                let _ = tx.send(ix);
            }
        });
        let action =
            UIAlertAction::actionWithTitle_style_handler(Some(&label), style, Some(&handler), mtm);
        alert.addAction(&action);
    }

    presenter.presentViewController_animated_completion(&alert, true, None);
    rx
}
