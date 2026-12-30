//! System notifications on iOS through the `UNUserNotificationCenter` API.
//!
//! Mirrors macOS's lazy notification worker so authorization prompts and XPC
//! waits never occur until the app posts a notification or registers a response
//! callback, and never block the main UI thread.

use block2::RcBlock;
use futures::{
    StreamExt as _,
    channel::{mpsc, oneshot},
};
use gpui::{
    ForegroundExecutor, SharedString, SystemNotification, SystemNotificationAction,
    SystemNotificationResponse, Task,
};
use gpui_util::collections::FxHashMap;
use objc2::{
    AnyThread, DefinedClass, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{Bool, ProtocolObject},
};
use objc2_foundation::{NSArray, NSBundle, NSError, NSObject, NSObjectProtocol, NSSet, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
    UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
    UNNotificationRequest, UNNotificationResponse, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use std::{cell::RefCell, rc::Rc};

type ResponseCallback = Rc<RefCell<Option<Box<dyn FnMut(SystemNotificationResponse)>>>>;

pub(crate) enum NotificationCommand {
    Show(SystemNotification),
    Dismiss(SharedString),
}

pub(crate) struct SystemNotificationState {
    initialized: bool,
    commands: Option<mpsc::UnboundedSender<(NotificationCommand, oneshot::Sender<()>)>>,
    callback: ResponseCallback,
    /// `UNUserNotificationCenter.delegate` is weak; keep the delegate alive here.
    _delegate: Option<Retained<IosNotificationResponseDelegate>>,
    _response_task: Option<Task<()>>,
}

impl SystemNotificationState {
    pub(crate) fn new() -> Self {
        Self {
            initialized: false,
            commands: None,
            callback: Rc::new(RefCell::new(None)),
            _delegate: None,
            _response_task: None,
        }
    }

    pub(crate) fn send(
        &mut self,
        foreground_executor: &ForegroundExecutor,
        command: NotificationCommand,
    ) -> Task<()> {
        self.initialize(foreground_executor);
        let Some(commands) = &self.commands else {
            return Task::ready(());
        };
        let (completed, completion) = oneshot::channel();
        if let Err(error) = commands.unbounded_send((command, completed)) {
            log::error!("iOS system notification worker disconnected: {error}");
            return Task::ready(());
        }
        foreground_executor.background_executor().spawn(async move {
            if let Err(error) = completion.await {
                log::error!(
                    "iOS system notification worker stopped before completing a command: {error}"
                );
            }
        })
    }

    pub(crate) fn on_response(
        &mut self,
        executor: &ForegroundExecutor,
        callback: Box<dyn FnMut(SystemNotificationResponse)>,
    ) {
        self.initialize(executor);
        *self.callback.borrow_mut() = Some(callback);
    }

    fn initialize(&mut self, executor: &ForegroundExecutor) {
        if self.initialized {
            return;
        }
        self.initialized = true;

        if NSBundle::mainBundle().bundleIdentifier().is_none() {
            log::info!("iOS system notifications disabled: not running from an app bundle");
            return;
        }

        let (sender, mut receiver) = mpsc::unbounded();
        let delegate = autoreleasepool(|_| {
            let delegate = IosNotificationResponseDelegate::new(sender);
            UNUserNotificationCenter::currentNotificationCenter()
                .setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            delegate
        });
        self._delegate = Some(delegate);

        let (commands, mut pending_commands) =
            mpsc::unbounded::<(NotificationCommand, oneshot::Sender<()>)>();
        executor
            .background_executor()
            .dedicated()
            .name("ios-system-notifications")
            .spawn(move |_| async move {
                let mut center = autoreleasepool(|_| NotificationCenter::new());
                while let Some((command, completed)) = pending_commands.next().await {
                    autoreleasepool(|_| match command {
                        NotificationCommand::Show(notification) => center.show(notification),
                        NotificationCommand::Dismiss(tag) => center.dismiss(&tag),
                    });
                    let _ = completed.send(());
                }
            })
            .detach();
        self.commands = Some(commands);

        let callback = self.callback.clone();
        self._response_task = Some(executor.spawn(async move {
            while let Some(response) = receiver.next().await {
                let taken = callback.borrow_mut().take();
                if let Some(mut taken) = taken {
                    taken(response);
                    callback.borrow_mut().get_or_insert(taken);
                }
            }
        }));
    }
}

struct NotificationCenter {
    center: Retained<UNUserNotificationCenter>,
    categories:
        FxHashMap<Vec<SystemNotificationAction>, (SharedString, Retained<UNNotificationCategory>)>,
    authorization_requested: bool,
}

impl NotificationCenter {
    fn new() -> Self {
        Self {
            center: UNUserNotificationCenter::currentNotificationCenter(),
            categories: FxHashMap::default(),
            authorization_requested: false,
        }
    }

    fn request_authorization(&mut self) {
        if self.authorization_requested {
            return;
        }
        self.authorization_requested = true;
        let completion = RcBlock::new(|granted: Bool, error: *mut NSError| {
            // SAFETY: When non-null, `error` is a valid `NSError` for this callback.
            if let Some(error) = unsafe { error.as_ref() } {
                log::warn!(
                    "iOS system notification authorization failed: {}",
                    error.localizedDescription()
                );
            } else if !granted.as_bool() {
                log::info!("iOS system notification authorization denied");
            }
        });
        self.center
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &completion,
            );
    }

    fn show(&mut self, notification: SystemNotification) {
        self.request_authorization();

        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&notification.title));
        content.setBody(&NSString::from_str(&notification.body.replace('%', "%%")));
        if !notification.actions.is_empty() {
            let category_identifier = self.register_category(&notification.actions);
            content.setCategoryIdentifier(&NSString::from_str(&category_identifier));
        }

        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&notification.tag),
            &content,
            None,
        );
        let completion = RcBlock::new(|error: *mut NSError| {
            // SAFETY: When non-null, `error` is a valid `NSError` for this callback.
            if let Some(error) = unsafe { error.as_ref() } {
                log::warn!(
                    "failed to deliver iOS system notification: {}",
                    error.localizedDescription()
                );
            }
        });
        self.center
            .addNotificationRequest_withCompletionHandler(&request, Some(&completion));
    }

    fn register_category(&mut self, actions: &[SystemNotificationAction]) -> SharedString {
        if let Some((identifier, _)) = self.categories.get(actions) {
            return identifier.clone();
        }

        let identifier = SharedString::from(format!(
            "gpui-ios-system-notification-{}",
            self.categories.len()
        ));
        let platform_actions: Vec<Retained<UNNotificationAction>> = actions
            .iter()
            .map(|action| {
                UNNotificationAction::actionWithIdentifier_title_options(
                    &NSString::from_str(&action.id),
                    &NSString::from_str(&action.label),
                    UNNotificationActionOptions::empty(),
                )
            })
            .collect();
        let category =
            UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                &NSString::from_str(&identifier),
                &NSArray::from_retained_slice(&platform_actions),
                &NSArray::new(),
                UNNotificationCategoryOptions::empty(),
            );

        self.categories
            .insert(actions.to_vec(), (identifier.clone(), category));
        let all: Vec<Retained<UNNotificationCategory>> = self
            .categories
            .values()
            .map(|(_, category)| category.clone())
            .collect();
        self.center
            .setNotificationCategories(&NSSet::from_retained_slice(&all));
        identifier
    }

    fn dismiss(&self, tag: &str) {
        let identifiers = NSArray::from_retained_slice(&[NSString::from_str(tag)]);
        self.center
            .removePendingNotificationRequestsWithIdentifiers(&identifiers);
        self.center
            .removeDeliveredNotificationsWithIdentifiers(&identifiers);
    }
}

struct DelegateIvars {
    sender: mpsc::UnboundedSender<SystemNotificationResponse>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "GPUIIosNotificationResponseDelegate"]
    #[ivars = DelegateIvars]
    struct IosNotificationResponseDelegate;

    unsafe impl NSObjectProtocol for IosNotificationResponseDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for IosNotificationResponseDelegate {
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive_notification_response(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion_handler: &block2::DynBlock<dyn Fn()>,
        ) {
            let tag = response.notification().request().identifier().to_string();
            let action = response.actionIdentifier();
            // SAFETY: `UNNotificationDefaultActionIdentifier` is an immutable system constant.
            let action_id = if &*action == unsafe { UNNotificationDefaultActionIdentifier } {
                None
            } else {
                Some(SharedString::from(action.to_string()))
            };
            let _ = self
                .ivars()
                .sender
                .unbounded_send(SystemNotificationResponse {
                    tag: SharedString::from(tag),
                    action_id,
                });
            completion_handler.call(());
        }

        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present_notification(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion_handler.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }
    }
);

impl IosNotificationResponseDelegate {
    fn new(sender: mpsc::UnboundedSender<SystemNotificationResponse>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars { sender });
        // SAFETY: `NSObject::init` is its designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}
