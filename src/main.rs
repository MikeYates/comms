#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

#[cfg(target_os = "macos")]
mod credentials;
#[cfg(target_os = "macos")]
mod email_html;
#[cfg(target_os = "macos")]
mod mail;
#[cfg(target_os = "macos")]
mod storage;
#[cfg(target_os = "macos")]
mod text_field;

#[cfg(target_os = "macos")]
mod app {
    use chrono::{DateTime, Datelike, Local, Utc};
    use gpui::AppContext;
    use gpui::{
        Animation, AnimationExt, App, Bounds, ClipboardItem, Context, DispatchPhase, Div, Entity,
        FontWeight, MouseButton, QuitMode, Render, Role, ScrollHandle, Task, TitlebarOptions,
        Transformation, Window, WindowAppearance, WindowBounds, WindowOptions, div, img, point,
        prelude::*, px, radians, rgb, rgba, size, svg,
    };
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSString;
    use std::cell::Cell;
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;
    use std::time::Duration;
    use tokio::runtime::Builder;
    use zeroize::Zeroizing;

    use crate::{
        credentials,
        email_html::{self, RenderedEmail},
        mail::{self, SyncResult},
        storage::{
            AccountSettings, DEFAULT_SYNC_INTERVAL_MINUTES, INBOX_PAGE_SIZE,
            MESSAGE_BODY_CACHE_CAPACITY, MailStore, MailboxFolder, MessageBody, MessageSummary,
            SYNC_INTERVAL_OPTIONS_MINUTES,
        },
        text_field::TextField,
    };

    struct Comms {
        showing_settings: bool,
        settings_section: SettingsSection,
        account_flow: Option<AccountFlow>,
        editing_account: Option<AccountSettings>,
        pending_delete_account: Option<AccountSettings>,
        form: AccountForm,
        compose: ComposeForm,
        store: Option<MailStore>,
        session_credentials: credentials::SessionCache,
        accounts: Vec<AccountSettings>,
        mailboxes: HashMap<String, Vec<MailboxFolder>>,
        expanded_accounts: HashSet<String>,
        account: Option<AccountSettings>,
        selected_mailbox: MailboxSelection,
        messages: Vec<MessageSummary>,
        selected_message: Option<MessageKey>,
        selected_body: Option<MessageBody>,
        selected_html: Option<RenderedEmail>,
        selected_html_text: Option<String>,
        html_selecting: bool,
        message_body_scroll: ScrollHandle,
        selected_html_loading: bool,
        selected_html_error: Option<String>,
        selected_loading: bool,
        selected_error: Option<String>,
        folder_loading: bool,
        showing_compose: bool,
        sending: bool,
        compose_status: Option<(String, bool)>,
        busy: bool,
        body_prefetching: bool,
        keychain_access_retrying: bool,
        keychain_access_retry_message: Option<String>,
        sync_interval_minutes: u32,
        background_syncing: bool,
        background_sync_task: Option<Task<()>>,
        sync_settings_status: Option<(String, bool)>,
        titlebar_drag_active: Rc<Cell<bool>>,
        status: Option<(String, bool)>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SettingsSection {
        General,
        Accounts,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum AccountFlow {
        ChooseProtocol,
        ImapSetup,
        JmapUnavailable,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum MailboxSelection {
        AllInbox,
        Account { account_id: String, mailbox: String },
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct MessageKey {
        account_id: String,
        mailbox: String,
        uid_validity: u32,
        uid: u32,
    }

    impl MessageKey {
        fn from_message(message: &MessageSummary) -> Self {
            Self {
                account_id: message.account_id.clone(),
                mailbox: message.mailbox.clone(),
                uid_validity: message.uid_validity,
                uid: message.uid,
            }
        }

        fn matches(&self, message: &MessageSummary) -> bool {
            self.account_id == message.account_id
                && self.mailbox == message.mailbox
                && self.uid_validity == message.uid_validity
                && self.uid == message.uid
        }
    }

    fn html_selection_point(
        position: gpui::Point<gpui::Pixels>,
        scroll: &ScrollHandle,
        display_scale: f32,
    ) -> email_html::HtmlSelectionPoint {
        let bounds = scroll.bounds();
        let offset = scroll.offset();
        let scale = display_scale.max(0.001);
        email_html::HtmlSelectionPoint {
            x: (f32::from(position.x) - f32::from(bounds.origin.x)) / scale,
            y: (f32::from(position.y) - f32::from(bounds.origin.y)) / scale,
            scroll_y: -f32::from(offset.y) / scale,
        }
    }

    struct ComposeForm {
        to: Entity<TextField>,
        subject: Entity<TextField>,
        body: Entity<TextField>,
    }

    impl ComposeForm {
        fn new(cx: &mut Context<Comms>) -> Self {
            Self {
                to: cx.new(|cx| TextField::new(cx, "name@example.com", false)),
                subject: cx.new(|cx| TextField::new(cx, "Subject", false)),
                body: cx.new(|cx| TextField::multiline(cx, "Write your message…")),
            }
        }

        fn clear(&self, cx: &mut Context<Comms>) {
            self.to.update(cx, |field, _| field.set_value(""));
            self.subject.update(cx, |field, _| field.set_value(""));
            self.body.update(cx, |field, _| field.set_value(""));
        }
    }

    struct AccountForm {
        display_name: Entity<TextField>,
        email: Entity<TextField>,
        imap_host: Entity<TextField>,
        imap_port: Entity<TextField>,
        smtp_host: Entity<TextField>,
        smtp_port: Entity<TextField>,
        username: Entity<TextField>,
        smtp_username: Entity<TextField>,
        imap_password: Entity<TextField>,
        smtp_password: Entity<TextField>,
    }

    impl AccountForm {
        fn new(cx: &mut Context<Comms>) -> Self {
            Self {
                display_name: cx.new(|cx| TextField::new(cx, "e.g. Work", false)),
                email: cx.new(|cx| TextField::new(cx, "name@example.com", false)),
                imap_host: cx.new(|cx| TextField::new(cx, "imap.example.com", false)),
                imap_port: cx.new(|cx| {
                    let mut field = TextField::new(cx, "IMAP port", false);
                    field.set_value("993");
                    field
                }),
                smtp_host: cx.new(|cx| TextField::new(cx, "smtp.example.com", false)),
                smtp_port: cx.new(|cx| {
                    let mut field = TextField::new(cx, "SMTP port", false);
                    field.set_value("465");
                    field
                }),
                username: cx.new(|cx| TextField::new(cx, "Usually your email address", false)),
                smtp_username: cx
                    .new(|cx| TextField::new(cx, "Leave blank to use the same username", false)),
                imap_password: cx.new(|cx| TextField::new(cx, "Incoming mail password", true)),
                smtp_password: cx
                    .new(|cx| TextField::new(cx, "Leave blank to use the same password", true)),
            }
        }

        fn input_text<C: AppContext>(&self, field: &Entity<TextField>, cx: &C) -> String {
            field.read_with(cx, |field, _| field.value().trim().to_owned())
        }

        fn account<C: AppContext>(
            &self,
            cx: &C,
            existing_id: Option<&str>,
        ) -> Result<AccountSettings, String> {
            let email = self.input_text(&self.email, cx);
            let imap_host = self.input_text(&self.imap_host, cx);
            let smtp_host = self.input_text(&self.smtp_host, cx);
            let username = self.input_text(&self.username, cx);
            let smtp_username = self.input_text(&self.smtp_username, cx);
            let imap_port = parse_port(&self.input_text(&self.imap_port, cx), "IMAP")?;
            let smtp_port = parse_port(&self.input_text(&self.smtp_port, cx), "SMTP")?;

            if !email.contains('@') || email.starts_with('@') || email.ends_with('@') {
                return Err("Enter a valid email address.".to_owned());
            }
            let username = if username.is_empty() {
                email.clone()
            } else {
                username
            };
            if imap_host.is_empty() || smtp_host.is_empty() || username.is_empty() {
                return Err("Enter both server addresses and your username.".to_owned());
            }

            Ok(AccountSettings {
                id: existing_id
                    .map(str::to_owned)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                display_name: self.input_text(&self.display_name, cx),
                email,
                imap_host,
                imap_port,
                smtp_host,
                smtp_port,
                username,
                smtp_username: if smtp_username.is_empty() {
                    self.input_text(&self.username, cx)
                } else {
                    smtp_username
                },
            })
        }

        fn take_passwords<C: AppContext>(
            &self,
            cx: &mut C,
        ) -> (zeroize::Zeroizing<String>, zeroize::Zeroizing<String>) {
            let imap = self.imap_password.update(cx, |field, _| field.take_value());
            let smtp = self.smtp_password.update(cx, |field, _| field.take_value());
            (imap, smtp)
        }

        fn from_account(account: &AccountSettings, cx: &mut Context<Comms>) -> Self {
            let form = Self::new(cx);
            form.display_name
                .update(cx, |field, _| field.set_value(&account.display_name));
            form.email
                .update(cx, |field, _| field.set_value(&account.email));
            form.imap_host
                .update(cx, |field, _| field.set_value(&account.imap_host));
            form.imap_port.update(cx, |field, _| {
                field.set_value(&account.imap_port.to_string())
            });
            form.smtp_host
                .update(cx, |field, _| field.set_value(&account.smtp_host));
            form.smtp_port.update(cx, |field, _| {
                field.set_value(&account.smtp_port.to_string())
            });
            form.username
                .update(cx, |field, _| field.set_value(&account.username));
            form.smtp_username
                .update(cx, |field, _| field.set_value(&account.smtp_username));
            form
        }
    }

    impl Comms {
        fn new(cx: &mut Context<Self>) -> Self {
            let form = AccountForm::new(cx);
            let compose = ComposeForm::new(cx);
            let (store, accounts, account, mailboxes, messages, status) =
                match MailStore::open_default() {
                    Ok(store) => match store.load_accounts() {
                        Ok(accounts) => {
                            let account = accounts.first().cloned();
                            let mailboxes = accounts
                                .iter()
                                .map(|account| {
                                    let mut folders =
                                        store.load_mailboxes(&account.id).unwrap_or_default();
                                    ensure_inbox_folder(&mut folders);
                                    (account.id.clone(), folders)
                                })
                                .collect::<HashMap<_, _>>();
                            match store.load_all_inbox() {
                                Ok(mut messages) => {
                                    sort_messages_by_date(&mut messages);
                                    (Some(store), accounts, account, mailboxes, messages, None)
                                }
                                Err(error) => (
                                    Some(store),
                                    accounts,
                                    account,
                                    mailboxes,
                                    Vec::new(),
                                    Some((
                                        format!(
                                            "Could not load the cached unified inbox: {error:#}"
                                        ),
                                        true,
                                    )),
                                ),
                            }
                        }
                        Err(error) => (
                            Some(store),
                            Vec::new(),
                            None,
                            HashMap::new(),
                            Vec::new(),
                            Some((format!("Could not load saved accounts: {error:#}"), true)),
                        ),
                    },
                    Err(error) => (
                        None,
                        Vec::new(),
                        None,
                        HashMap::new(),
                        Vec::new(),
                        Some((
                            format!("Could not open local mail storage: {error:#}"),
                            true,
                        )),
                    ),
                };
            let sync_interval_minutes = store
                .as_ref()
                .and_then(|store| store.load_sync_interval_minutes().ok())
                .unwrap_or(DEFAULT_SYNC_INTERVAL_MINUTES);
            let session_credentials = credentials::SessionCache::shared();
            let mut app = Self {
                showing_settings: false,
                settings_section: SettingsSection::General,
                account_flow: None,
                editing_account: None,
                pending_delete_account: None,
                form,
                compose,
                store,
                session_credentials,
                accounts,
                mailboxes,
                expanded_accounts: account
                    .as_ref()
                    .map(|account| HashSet::from([account.id.clone()]))
                    .unwrap_or_default(),
                account,
                selected_mailbox: MailboxSelection::AllInbox,
                messages,
                selected_message: None,
                selected_body: None,
                selected_html: None,
                selected_html_text: None,
                html_selecting: false,
                message_body_scroll: ScrollHandle::new(),
                selected_html_loading: false,
                selected_html_error: None,
                selected_loading: false,
                selected_error: None,
                folder_loading: false,
                showing_compose: false,
                sending: false,
                compose_status: None,
                busy: false,
                body_prefetching: false,
                keychain_access_retrying: false,
                keychain_access_retry_message: None,
                sync_interval_minutes,
                background_syncing: false,
                background_sync_task: None,
                sync_settings_status: None,
                titlebar_drag_active: Rc::new(Cell::new(false)),
                status,
            };
            app.restart_background_sync_task(cx);
            app
        }

        fn restart_background_sync_task(&mut self, cx: &mut Context<Self>) {
            self.background_sync_task = None;
            let interval = Duration::from_secs(u64::from(self.sync_interval_minutes) * 60);
            self.background_sync_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(interval).await;
                    if this
                        .update(cx, |app, cx| app.sync_all_accounts_in_background(cx))
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }

        fn set_sync_interval(&mut self, minutes: u32, cx: &mut Context<Self>) {
            if !SYNC_INTERVAL_OPTIONS_MINUTES.contains(&minutes)
                || minutes == self.sync_interval_minutes
            {
                return;
            }
            let result = MailStore::open_default()
                .and_then(|mut store| store.save_sync_interval_minutes(minutes));
            match result {
                Ok(()) => {
                    self.sync_interval_minutes = minutes;
                    self.restart_background_sync_task(cx);
                    self.sync_settings_status = Some((
                        format!("Background sync will run every {minutes} minutes."),
                        false,
                    ));
                }
                Err(error) => {
                    self.sync_settings_status =
                        Some((format!("Could not save the sync interval: {error:#}"), true));
                }
            }
            cx.notify();
        }

        fn sidebar(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let mut folders = div()
                .id("mail-navigation")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .pt_3()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .id("folder-all-inbox")
                        .role(Role::Button)
                        .aria_label("All Inbox")
                        .aria_selected(self.selected_mailbox == MailboxSelection::AllInbox)
                        .tab_index(0)
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .text_size(px(13.0))
                        .text_color(colors.sidebar_ink)
                        .when(self.selected_mailbox == MailboxSelection::AllInbox, |row| {
                            row.bg(colors.sidebar_selected)
                        })
                        .when(self.selected_mailbox != MailboxSelection::AllInbox, |row| {
                            row.hover(|style| style.bg(colors.sidebar_hover))
                        })
                        .cursor_pointer()
                        .child(icon(
                            include_bytes!("../assets/feather/inbox.svg"),
                            colors.sidebar_ink,
                            15.0,
                        ))
                        .child("All Inbox")
                        .on_click(cx.listener(|app, _, _, cx| app.select_all_inbox(cx))),
                );

            for account in &self.accounts {
                let account_id = account.id.clone();
                let expanded = self.expanded_accounts.contains(&account.id);
                let disclosure_animation_id =
                    format!("account-disclosure-{}-{expanded}", account.id);
                let title = if account.display_name.trim().is_empty() {
                    account.email.clone()
                } else {
                    account.display_name.clone()
                };
                folders = folders.child(
                    div()
                        .id(format!("account-menu-{}", account.id))
                        .role(Role::Button)
                        .aria_label(format!("{} folders", title))
                        .tab_index(0)
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .text_size(px(12.0))
                        .text_color(colors.sidebar_ink)
                        .hover(|style| style.bg(colors.sidebar_hover))
                        .cursor_pointer()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_ellipsis()
                                .child(title.clone()),
                        )
                        .child(
                            svg()
                                .data(include_bytes!("../assets/feather/chevron-left.svg"))
                                .size(px(14.0))
                                .text_color(colors.sidebar_ink)
                                .with_animation(
                                    disclosure_animation_id,
                                    Animation::new(Duration::from_millis(120)).with_max_fps(30.0),
                                    move |chevron, progress| {
                                        let start = if expanded {
                                            0.0
                                        } else {
                                            -std::f32::consts::FRAC_PI_2
                                        };
                                        let end = if expanded {
                                            -std::f32::consts::FRAC_PI_2
                                        } else {
                                            0.0
                                        };
                                        chevron.with_transformation(Transformation::rotate(
                                            radians(start + (end - start) * progress),
                                        ))
                                    },
                                ),
                        )
                        .on_click(cx.listener(move |app, _, _, cx| {
                            if !app.expanded_accounts.remove(&account_id) {
                                app.expanded_accounts.insert(account_id.clone());
                            }
                            cx.notify();
                        })),
                );

                if expanded {
                    let mut account_folders =
                        self.mailboxes.get(&account.id).cloned().unwrap_or_default();
                    ensure_inbox_folder(&mut account_folders);
                    for folder in account_folders {
                        let account_id = account.id.clone();
                        let mailbox = folder.mailbox.clone();
                        let selected = matches!(
                            &self.selected_mailbox,
                            MailboxSelection::Account { account_id: selected_account, mailbox: selected_mailbox }
                                if selected_account == &account_id && selected_mailbox == &mailbox
                        );
                        let folder_id = format!("mailbox-{}-{}", account.id, mailbox);
                        folders = folders.child(
                            div()
                                .id(folder_id)
                                .role(Role::Button)
                                .aria_label(format!("{} {}", title, folder.label))
                                .aria_selected(selected)
                                .tab_index(0)
                                .w_full()
                                .flex()
                                .items_center()
                                .gap_2()
                                .pl(px(30.0))
                                .pr_3()
                                .py_2()
                                .rounded_md()
                                .text_size(px(12.0))
                                .text_color(colors.sidebar_ink)
                                .when(selected, |row| row.bg(colors.sidebar_selected))
                                .when(!selected, |row| {
                                    row.hover(|style| style.bg(colors.sidebar_hover))
                                })
                                .cursor_pointer()
                                .child(icon(folder_icon(&folder.label), colors.sidebar_ink, 13.0))
                                .child(folder.label)
                                .on_click(cx.listener(move |app, _, _, cx| {
                                    app.select_account_folder(
                                        account_id.clone(),
                                        mailbox.clone(),
                                        cx,
                                    );
                                })),
                        );
                    }
                }
            }

            div()
                .w(px(220.0))
                .flex_none()
                .h_full()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_5()
                .bg(colors.sidebar)
                .border_r_1()
                .border_color(rgb(0x303030))
                .child(
                    div()
                        .id("new-mail")
                        .role(Role::Button)
                        .aria_label("New Mail")
                        .tab_index(0)
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(colors.sidebar_ink)
                        .text_size(px(13.0))
                        .text_color(colors.sidebar)
                        .hover(|style| style.bg(colors.sidebar_muted))
                        .cursor_pointer()
                        .child(icon(
                            include_bytes!("../assets/feather/mail.svg"),
                            colors.sidebar,
                            15.0,
                        ))
                        .child("New Mail")
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.showing_compose = true;
                            app.compose_status = None;
                            cx.notify();
                        })),
                )
                .child(folders)
                .child(div().flex_1())
                .child(
                    div().w_full().flex().justify_end().child(
                        div()
                            .id("open-settings")
                            .role(Role::Button)
                            .aria_label("Settings")
                            .tab_index(0)
                            .w(px(38.0))
                            .h(px(38.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(0x303030))
                            .text_color(colors.sidebar_ink)
                            .hover(|style| style.bg(colors.sidebar_hover))
                            .cursor_pointer()
                            .child(icon(
                                include_bytes!("../assets/feather/settings.svg"),
                                colors.sidebar_ink,
                                16.0,
                            ))
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.showing_settings = true;
                                app.settings_section = SettingsSection::General;
                                cx.notify();
                            })),
                    ),
                )
        }

        fn clear_html_selection(&mut self) {
            self.html_selecting = false;
            self.selected_html_text = None;
        }

        fn observe_html_selection_updates(
            &mut self,
            key: MessageKey,
            mut updates: tokio::sync::mpsc::UnboundedReceiver<email_html::HtmlSelectionUpdate>,
            cx: &mut Context<Self>,
        ) {
            cx.spawn(async move |this, cx| {
                while let Some(update) = updates.recv().await {
                    this.update(cx, |app, cx| {
                        if app.selected_message.as_ref() != Some(&key) {
                            return;
                        }
                        app.selected_html_text = update.text;
                        if let Some(rendered) = app.selected_html.as_mut() {
                            for (index, image) in update.tiles {
                                if let Some(tile) = rendered.tiles.get_mut(index) {
                                    tile.image = image;
                                }
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();
        }

        fn select_all_inbox(&mut self, cx: &mut Context<Self>) {
            self.selected_mailbox = MailboxSelection::AllInbox;
            self.folder_loading = false;
            self.selected_message = None;
            self.selected_body = None;
            self.selected_html = None;
            self.clear_html_selection();
            self.selected_loading = false;
            self.selected_error = None;
            match MailStore::open_default().and_then(|store| store.load_all_inbox()) {
                Ok(mut messages) => {
                    sort_messages_by_date(&mut messages);
                    messages.truncate(INBOX_PAGE_SIZE);
                    self.messages = messages;
                    self.status = None;
                }
                Err(error) => {
                    self.messages.clear();
                    self.status = Some((format!("Could not load All Inbox: {error:#}"), true));
                }
            }
            cx.notify();
        }

        fn reload_selected_messages(&mut self) {
            let result = MailStore::open_default().and_then(|store| match &self.selected_mailbox {
                MailboxSelection::AllInbox => store.load_all_inbox(),
                MailboxSelection::Account {
                    account_id,
                    mailbox,
                } => store.load_mailbox(account_id, mailbox),
            });
            match result {
                Ok(mut messages) => {
                    sort_messages_by_date(&mut messages);
                    messages.truncate(INBOX_PAGE_SIZE);
                    self.messages = messages;
                }
                Err(error) => {
                    self.messages.clear();
                    self.status =
                        Some((format!("Could not refresh this mailbox: {error:#}"), true));
                }
            }
        }

        fn select_account_folder(
            &mut self,
            account_id: String,
            mailbox: String,
            cx: &mut Context<Self>,
        ) {
            let selection = MailboxSelection::Account {
                account_id: account_id.clone(),
                mailbox: mailbox.clone(),
            };
            if self.selected_mailbox == selection && self.folder_loading {
                return;
            }
            let Some(account) = self
                .accounts
                .iter()
                .find(|account| account.id == account_id)
                .cloned()
            else {
                return;
            };
            self.account = Some(account.clone());
            self.selected_mailbox = selection;
            self.selected_message = None;
            self.selected_body = None;
            self.selected_html = None;
            self.clear_html_selection();
            self.selected_loading = false;
            self.selected_error = None;
            self.status = None;
            match MailStore::open_default()
                .and_then(|store| store.load_mailbox(&account.id, &mailbox))
            {
                Ok(mut messages) => {
                    sort_messages_by_date(&mut messages);
                    self.messages = messages;
                }
                Err(error) => {
                    self.messages.clear();
                    self.status =
                        Some((format!("Could not load the cached folder: {error:#}"), true));
                }
            }
            self.folder_loading = self.messages.is_empty();
            cx.notify();
            self.sync_account_folder(account, mailbox, cx);
        }

        fn sync_account_folder(
            &mut self,
            account: AccountSettings,
            mailbox: String,
            cx: &mut Context<Self>,
        ) {
            let selection = MailboxSelection::Account {
                account_id: account.id.clone(),
                mailbox: mailbox.clone(),
            };
            let account_id = account.id.clone();
            let session_credentials = self.session_credentials.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        let imap_password =
                            session_credentials.load_imap(&account).map_err(|error| {
                                format!("Could not read Keychain credentials: {error:#}")
                            })?;
                        let runtime = Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "Could not start the mail connection.".to_owned())?;
                        let sync = runtime
                            .block_on(mail::sync_mailbox_headers(
                                &account,
                                imap_password.as_str(),
                                &mailbox,
                            ))
                            .map_err(|error| format!("Could not sync this folder: {error:#}"))?;
                        let mut store = MailStore::open_default().map_err(|error| {
                            format!("Could not open local mail storage: {error:#}")
                        })?;
                        store
                            .save_sync(&account, &mailbox, sync.uid_validity, &sync.messages)
                            .map_err(|error| {
                                format!("Could not save folder messages: {error:#}")
                            })?;
                        if !sync.mailboxes.is_empty() {
                            store.save_mailboxes(&account.id, &sync.mailboxes).map_err(
                                |error| format!("Could not save account folders: {error:#}"),
                            )?;
                        }
                        let messages =
                            store.load_mailbox(&account.id, &mailbox).map_err(|error| {
                                format!("Could not load synced folder messages: {error:#}")
                            })?;
                        Ok::<_, String>((sync.mailboxes, messages))
                    })
                    .await;
                this.update(cx, |app, cx| {
                    if app.selected_mailbox == selection {
                        app.folder_loading = false;
                        match result {
                            Ok((mailboxes, mut messages)) => {
                                if !mailboxes.is_empty() {
                                    let mut mailboxes = mailboxes;
                                    ensure_inbox_folder(&mut mailboxes);
                                    app.mailboxes.insert(account_id, mailboxes);
                                }
                                sort_messages_by_date(&mut messages);
                                app.messages = messages;
                                app.status = None;
                            }
                            Err(error) => {
                                app.status = Some((error, true));
                            }
                        }
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }

        fn mailbox_view(
            &self,
            colors: Palette,
            html_display_width: f32,
            cx: &mut Context<Self>,
        ) -> Div {
            let mut content = div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .bg(colors.background);

            if let Some((message, is_error)) = &self.status {
                content = content.child(status_line(message, *is_error, colors));
            }

            let mut rows = div()
                .id("inbox-scroll")
                .w(px(420.0))
                .flex_none()
                .h_full()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .border_r_1()
                .border_color(rgb(0x303030));
            if self.busy && self.messages.is_empty() {
                rows = rows.child(empty_state(
                    "Connecting…",
                    "Comms is checking the server login and loading recent inbox headers.",
                    colors,
                ));
            } else if self.folder_loading && self.messages.is_empty() {
                rows = rows.child(empty_state(
                    "Loading folder…",
                    "Comms is checking this mailbox for recent messages.",
                    colors,
                ));
            } else if self.accounts.is_empty() {
                rows = rows.child(empty_state(
                    "No account connected",
                    "Add an account from Settings to load your inbox.",
                    colors,
                ));
            } else if self.messages.is_empty() {
                let title = match &self.selected_mailbox {
                    MailboxSelection::AllInbox => "All Inbox is empty".to_owned(),
                    MailboxSelection::Account {
                        account_id,
                        mailbox,
                    } => self
                        .mailboxes
                        .get(account_id)
                        .and_then(|folders| {
                            folders.iter().find(|folder| folder.mailbox == *mailbox)
                        })
                        .map(|folder| format!("{} is empty", folder.label))
                        .unwrap_or_else(|| "Folder is empty".to_owned()),
                };
                rows = rows.child(empty_state(
                    &title,
                    "This mailbox has no cached messages yet. It will update when its folder is synced.",
                    colors,
                ));
            } else {
                for message in &self.messages {
                    rows = rows.child(self.message_row(message, colors, cx));
                }
            }

            content = content.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(rows)
                    .child(self.reader_view(colors, html_display_width, cx)),
            );
            content
        }

        fn reader_view(
            &self,
            colors: Palette,
            html_display_width: f32,
            cx: &mut Context<Self>,
        ) -> impl IntoElement {
            let pane = div()
                .id("message-reader")
                .flex_1()
                .min_w_0()
                .h_full()
                .bg(colors.background);
            let Some(message) = self.selected_message.as_ref().and_then(|selected| {
                self.messages
                    .iter()
                    .find(|message| selected.matches(message))
            }) else {
                return pane;
            };

            let mut content = div().h_full().flex().flex_col().child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_6()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .text_size(px(18.0))
                            .text_color(colors.ink)
                            .child(mail::decode_header(message.subject.as_bytes())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(message.sender.clone())
                            .child(message.date.clone()),
                    ),
            );
            if self.selected_loading && self.selected_body.is_none() {
                content = content.child(loading_message_state(colors));
            } else if let Some(body) = &self.selected_body {
                let has_html = body.html.is_some();
                let scroll_handle = self.message_body_scroll.clone();
                let mut body_content = div()
                    .id("message-body-scroll")
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&scroll_handle)
                    .tab_index(0)
                    .focusable()
                    .text_size(px(14.0))
                    .text_color(colors.ink)
                    .on_key_down({
                        let entity = cx.entity().clone();
                        move |event, _, app| {
                            if event.keystroke.key.eq_ignore_ascii_case("c")
                                && event.keystroke.modifiers.platform
                            {
                                app.update_entity(&entity, |state, cx| {
                                    if let Some(text) = state.selected_html_text.clone() {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    }
                                });
                            }
                        }
                    });

                if body.needs_refresh && self.selected_loading {
                    body_content = body_content.child(loading_status_row(
                        colors,
                        "Updating saved message.",
                        "cached-body-loader",
                    ));
                } else if body.needs_refresh && self.selected_error.is_some() {
                    body_content = body_content.child(
                        div()
                            .pb_3()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child("Could not refresh this saved message."),
                    );
                }

                if has_html {
                    if let Some(rendered) = &self.selected_html {
                        let scale = html_display_width / 720.0;
                        let app_entity = cx.entity().clone();
                        let selection_scroll = scroll_handle.clone();
                        let mut html_page = div()
                            .w(px(html_display_width))
                            .bg(rgb(0xffffff))
                            .flex()
                            .flex_col()
                            .on_mouse_down_all({
                                let app_entity = app_entity.clone();
                                let selection_scroll = selection_scroll.clone();
                                move |event, phase, hitbox, window, app| {
                                    if phase != DispatchPhase::Capture
                                        || event.button != MouseButton::Left
                                        || !hitbox.is_hovered(window)
                                    {
                                        return;
                                    }
                                    let point = html_selection_point(
                                        event.position,
                                        &selection_scroll,
                                        scale,
                                    );
                                    app.update_entity(&app_entity, |state, cx| {
                                        state.html_selecting = true;
                                        state.selected_html_text = None;
                                        if let Some(rendered) = state.selected_html.as_ref() {
                                            rendered.selection.begin(point);
                                        }
                                        cx.notify();
                                    });
                                }
                            })
                            .on_mouse_move_all({
                                let app_entity = app_entity.clone();
                                let selection_scroll = selection_scroll.clone();
                                move |event, phase, _, _, app| {
                                    if phase != DispatchPhase::Capture
                                        || event.pressed_button != Some(MouseButton::Left)
                                    {
                                        return;
                                    }
                                    let point = html_selection_point(
                                        event.position,
                                        &selection_scroll,
                                        scale,
                                    );
                                    app.update_entity(&app_entity, |state, _| {
                                        if state.html_selecting {
                                            if let Some(rendered) = state.selected_html.as_ref() {
                                                rendered.selection.extend(point);
                                            }
                                        }
                                    });
                                }
                            })
                            .on_mouse_up_all({
                                let app_entity = app_entity.clone();
                                move |event, phase, _, _, app| {
                                    if phase != DispatchPhase::Capture
                                        || event.button != MouseButton::Left
                                    {
                                        return;
                                    }
                                    let point = html_selection_point(
                                        event.position,
                                        &selection_scroll,
                                        scale,
                                    );
                                    app.update_entity(&app_entity, |state, cx| {
                                        if state.html_selecting {
                                            state.html_selecting = false;
                                            if let Some(rendered) = state.selected_html.as_ref() {
                                                rendered.selection.finish(point);
                                            }
                                            cx.notify();
                                        }
                                    });
                                }
                            });
                        for tile in &rendered.tiles {
                            html_page = html_page.child(
                                img(tile.image.clone())
                                    .w(px(html_display_width))
                                    .h(px(tile.logical_height * scale)),
                            );
                        }
                        body_content = body_content.child(html_page);
                        if rendered.truncated {
                            body_content = body_content.child(
                                div()
                                    .pt_3()
                                    .text_size(px(12.0))
                                    .text_color(colors.muted)
                                    .child(
                                        "The HTML message is clipped at the local rendering limit.",
                                    ),
                            );
                        }
                    } else {
                        if self.selected_html_loading {
                            body_content = body_content.child(loading_status_row(
                                colors,
                                "Preparing HTML message.",
                                "html-body-loader",
                            ));
                        } else if self.selected_html_error.is_some() {
                            body_content = body_content.child(
                                div()
                                    .pb_3()
                                    .text_size(px(12.0))
                                    .text_color(colors.muted)
                                    .child("HTML message could not be displayed."),
                            );
                        } else {
                            body_content = body_content.child(empty_state(
                                "HTML message unavailable",
                                "This message does not have a rendered HTML body.",
                                colors,
                            ));
                        }
                    }
                } else {
                    body_content = body_content.child(empty_state(
                        "No HTML version",
                        "This message does not include an HTML body.",
                        colors,
                    ));
                }
                content = content.child(body_content);
            } else if let Some(error) = &self.selected_error {
                content = content.child(empty_state("Could not open message", error, colors));
            }
            pane.child(content)
        }

        fn message_row(
            &self,
            message: &MessageSummary,
            colors: Palette,
            cx: &mut Context<Self>,
        ) -> impl IntoElement {
            let key = MessageKey::from_message(message);
            let message_for_click = message.to_owned();
            let selected = self
                .selected_message
                .as_ref()
                .is_some_and(|selected| selected == &key);
            let sender_name = sender_display_name(&message.sender).to_owned();
            let subject = mail::decode_header(message.subject.as_bytes());
            let message_date = format_message_date(&message.date);
            let message_color = if message.is_seen {
                colors.muted
            } else {
                colors.ink
            };
            div()
                .id(format!(
                    "message-{}-{}-{}-{}",
                    message.account_id, message.mailbox, message.uid_validity, message.uid
                ))
                .role(Role::Button)
                .aria_label(format!("{}: {}", message.sender, subject))
                .aria_selected(selected)
                .tab_index(0)
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_3()
                .border_b_1()
                .border_color(colors.border)
                .when(selected, |row| row.bg(colors.selected))
                .when(!selected && !message.is_seen, |row| row.bg(colors.surface))
                .when(!selected && message.is_seen, |row| {
                    row.hover(|style| style.bg(colors.hover))
                })
                .cursor_pointer()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::NORMAL)
                                        .text_color(message_color)
                                        .child(sender_name),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::LIGHT)
                                        .text_color(message_color)
                                        .child(message_date),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .text_size(px(13.0))
                                .font_weight(if message.is_seen {
                                    FontWeight::NORMAL
                                } else {
                                    FontWeight::SEMIBOLD
                                })
                                .text_color(message_color)
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(subject),
                        ),
                )
                .on_click(cx.listener(move |app, _, _, cx| {
                    app.select_message(message_for_click.clone(), cx);
                }))
        }

        fn general_settings_view(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let mut options = div().w_full().flex().flex_col().gap_2();
            for minutes in SYNC_INTERVAL_OPTIONS_MINUTES {
                let selected = self.sync_interval_minutes == minutes;
                let label = if minutes == 1 {
                    "Every minute".to_owned()
                } else {
                    format!("Every {minutes} minutes")
                };
                options = options.child(
                    div()
                        .id(format!("sync-interval-{minutes}"))
                        .role(Role::Button)
                        .aria_label(label.clone())
                        .aria_selected(selected)
                        .tab_index(0)
                        .w_full()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(if selected { colors.ink } else { colors.border })
                        .text_size(px(13.0))
                        .text_color(colors.ink)
                        .when(selected, |option| option.bg(colors.selected))
                        .when(!selected, |option| {
                            option.hover(|style| style.bg(colors.hover))
                        })
                        .cursor_pointer()
                        .child(label)
                        .on_click(cx.listener(move |app, _, _, cx| {
                            app.set_sync_interval(minutes, cx);
                        })),
                );
            }
            let mut pane = div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .gap_5()
                .p_5()
                .bg(colors.background)
                .child(
                    div()
                        .text_size(px(16.0))
                        .text_color(colors.ink)
                        .child("General"),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(colors.ink)
                                .child("Background sync"),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(colors.muted)
                                .child("Check connected IMAP accounts while Comms is open."),
                        ),
                )
                .child(options);
            if let Some((message, is_error)) = &self.sync_settings_status {
                pane = pane.child(status_line(message, *is_error, colors));
            }
            pane
        }

        fn settings_modal(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let general_selected = self.settings_section == SettingsSection::General;
            let accounts_selected = self.settings_section == SettingsSection::Accounts;
            let right_pane = if general_selected {
                self.general_settings_view(colors, cx)
            } else {
                self.accounts_settings_view(colors, cx)
            };
            let dialog = div()
                .id("settings-modal")
                .w(px(760.0))
                .h(px(540.0))
                .max_h(px(700.0))
                .flex()
                .flex_col()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_5()
                        .py_4()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            div()
                                .text_size(px(16.0))
                                .text_color(colors.ink)
                                .child("Settings"),
                        )
                        .child(button(
                            "close-settings",
                            "Close",
                            div(),
                            colors,
                            cx.listener(|app, _, _, cx| {
                                app.showing_settings = false;
                                app.account_flow = None;
                                app.pending_delete_account = None;
                                cx.notify();
                            }),
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .child(
                            div()
                                .w(px(190.0))
                                .flex_none()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .p_3()
                                .border_r_1()
                                .border_color(colors.border)
                                .child(settings_nav_item(
                                    "settings-general-nav",
                                    "General",
                                    general_selected,
                                    colors,
                                    cx.listener(|app, _, _, cx| {
                                        app.settings_section = SettingsSection::General;
                                        cx.notify();
                                    }),
                                ))
                                .child(settings_nav_item(
                                    "settings-accounts-nav",
                                    "Accounts",
                                    accounts_selected,
                                    colors,
                                    cx.listener(|app, _, _, cx| {
                                        app.settings_section = SettingsSection::Accounts;
                                        cx.notify();
                                    }),
                                )),
                        )
                        .child(right_pane),
                );
            div()
                .absolute()
                .occlude()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .bg(rgba(0x00000070))
                .child(dialog)
        }

        fn accounts_settings_view(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let mut rows = div()
                .id("account-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .border_t_1()
                .border_color(colors.border);
            if self.accounts.is_empty() {
                rows = rows.child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .px_5()
                        .text_size(px(13.0))
                        .text_color(colors.muted)
                        .child("No connected accounts."),
                );
            } else {
                for account in &self.accounts {
                    let account_for_use = account.clone();
                    let account_for_sync = account.clone();
                    let account_for_edit = account.clone();
                    let account_for_delete = account.clone();
                    let active = self
                        .account
                        .as_ref()
                        .is_some_and(|current| current.id == account.id);
                    let title = if account.display_name.trim().is_empty() {
                        account.email.clone()
                    } else {
                        account.display_name.clone()
                    };
                    let mut actions = div().flex().items_center().gap_1();
                    if active {
                        actions = actions.child(
                            div()
                                .px_2()
                                .text_size(px(11.0))
                                .text_color(colors.muted)
                                .child("Active"),
                        );
                    } else {
                        actions = actions.child(compact_action(
                            format!("use-account-{}", account.id),
                            "Use",
                            None,
                            colors,
                            cx.listener(move |app, _, _, cx| {
                                app.activate_account(account_for_use.clone(), cx);
                            }),
                        ));
                    }
                    actions = actions
                        .child(compact_action(
                            format!("sync-account-{}", account.id),
                            "Sync",
                            Some(include_bytes!("../assets/feather/refresh-cw.svg")),
                            colors,
                            cx.listener(move |app, _, _, cx| {
                                app.account = Some(account_for_sync.clone());
                                app.expanded_accounts.insert(account_for_sync.id.clone());
                                app.selected_mailbox = MailboxSelection::Account {
                                    account_id: account_for_sync.id.clone(),
                                    mailbox: "INBOX".to_owned(),
                                };
                                app.selected_message = None;
                                app.selected_body = None;
                                app.selected_loading = false;
                                app.selected_error = None;
                                app.folder_loading = false;
                                app.reload_selected_messages();
                                app.sync_now(cx);
                            }),
                        ))
                        .child(compact_action(
                            format!("edit-account-{}", account.id),
                            "Edit",
                            Some(include_bytes!("../assets/feather/edit-2.svg")),
                            colors,
                            cx.listener(move |app, _, _, cx| {
                                app.edit_account(account_for_edit.clone(), cx);
                            }),
                        ))
                        .child(compact_action(
                            format!("delete-account-{}", account.id),
                            "Delete",
                            Some(include_bytes!("../assets/feather/trash-2.svg")),
                            colors,
                            cx.listener(move |app, _, _, cx| {
                                app.pending_delete_account = Some(account_for_delete.clone());
                                cx.notify();
                            }),
                        ));
                    rows = rows.child(
                        div()
                            .w_full()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .px_4()
                            .py_3()
                            .border_b_1()
                            .border_color(colors.border)
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(colors.ink)
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(colors.muted)
                                            .child(format!("{} · IMAP + SMTP", account.email)),
                                    ),
                            )
                            .child(actions),
                    );
                }
            }
            let mut pane = div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .p_5()
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .pb_4()
                        .child(
                            div()
                                .text_size(px(16.0))
                                .text_color(colors.ink)
                                .child("Accounts"),
                        )
                        .child(button(
                            "add-account",
                            "Add account",
                            icon(
                                include_bytes!("../assets/feather/user-plus.svg"),
                                colors.ink,
                                14.0,
                            ),
                            colors,
                            cx.listener(|app, _, _, cx| {
                                app.form = AccountForm::new(cx);
                                app.editing_account = None;
                                app.status = None;
                                app.account_flow = Some(AccountFlow::ChooseProtocol);
                                cx.notify();
                            }),
                        )),
                );
            if let Some((message, is_error)) = &self.status {
                pane = pane.child(status_line(message, *is_error, colors));
            }
            pane.child(rows)
        }

        fn add_account_chooser(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let dialog = div()
                .id("add-account-chooser")
                .w(px(500.0))
                .max_h(px(560.0))
                .flex()
                .flex_col()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_5()
                        .py_4()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            div()
                                .text_size(px(16.0))
                                .text_color(colors.ink)
                                .child("Add account"),
                        )
                        .child(button(
                            "close-account-chooser",
                            "Close",
                            div(),
                            colors,
                            cx.listener(|app, _, _, cx| app.close_account_flow(cx)),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_5()
                        .child(protocol_option(
                            "choose-imap-smtp",
                            "IMAP + SMTP",
                            "Connect using incoming and outgoing mail server details.",
                            include_bytes!("../assets/feather/mail.svg"),
                            colors,
                            cx.listener(|app, _, _, cx| {
                                app.form = AccountForm::new(cx);
                                app.editing_account = None;
                                app.status = None;
                                app.account_flow = Some(AccountFlow::ImapSetup);
                                cx.notify();
                            }),
                        ))
                        .child(protocol_option(
                            "choose-jmap",
                            "JMAP",
                            "Choose a JMAP connection.",
                            include_bytes!("../assets/feather/link-2.svg"),
                            colors,
                            cx.listener(|app, _, _, cx| {
                                app.account_flow = Some(AccountFlow::JmapUnavailable);
                                cx.notify();
                            }),
                        )),
                );
            overlay(dialog)
        }

        fn jmap_unavailable_modal(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let dialog = div()
                .id("jmap-unavailable-modal")
                .w(px(480.0))
                .flex()
                .flex_col()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_5()
                        .py_4()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            div()
                                .text_size(px(16.0))
                                .text_color(colors.ink)
                                .child("JMAP account"),
                        )
                        .child(button(
                            "close-jmap-unavailable",
                            "Close",
                            div(),
                            colors,
                            cx.listener(|app, _, _, cx| app.close_account_flow(cx)),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_5()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(colors.ink)
                                .child("JMAP connection support is not available in this build. No account was added."),
                        )
                        .child(button(
                            "back-to-account-methods",
                            "Back to connection types",
                            icon(
                                include_bytes!("../assets/feather/arrow-left.svg"),
                                colors.ink,
                                14.0,
                            ),
                            colors,
                            cx.listener(|app, _, _, cx| {
                                app.account_flow = Some(AccountFlow::ChooseProtocol);
                                cx.notify();
                            }),
                        )),
                );
            overlay(dialog)
        }

        fn keychain_access_modal(
            &self,
            issue: credentials::KeychainAccessIssue,
            colors: Palette,
            cx: &mut Context<Self>,
        ) -> Div {
            let account_name = self
                .accounts
                .iter()
                .find(|account| account.id == issue.account_id)
                .map(|account| account.email.as_str())
                .unwrap_or("this account")
                .to_owned();
            let protocol = issue.protocol.label();
            let retrying = self.keychain_access_retrying;
            let button_label = if retrying {
                "Waiting for Keychain…"
            } else {
                "Show Keychain Prompt Again"
            };
            let mut dialog = div()
                .id("keychain-access-modal")
                .aria_label("Keychain access required")
                .aria_modal(true)
                .w(px(460.0))
                .flex()
                .flex_col()
                .gap_4()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .p_6()
                .child(
                    div()
                        .text_size(px(18.0))
                        .text_color(colors.ink)
                        .child("Keychain access required"),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(colors.muted)
                        .child(format!(
                            "Comms needs access to the saved {protocol} password for {account_name} to load and sync email."
                        )),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(colors.muted)
                        .child("Choose Allow if macOS shows a Keychain prompt."),
                );
            if let Some(message) = &self.keychain_access_retry_message {
                dialog = dialog.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(colors.ink)
                        .child(message.clone()),
                );
            }
            let retry_button = div()
                .id("retry-keychain-access")
                .role(Role::Button)
                .aria_label(button_label)
                .aria_disabled(retrying)
                .tab_index(0)
                .flex()
                .items_center()
                .justify_center()
                .px_4()
                .py_2()
                .rounded_md()
                .text_size(px(13.0))
                .text_color(colors.background)
                .bg(colors.ink)
                .when(!retrying, |button| {
                    button.cursor_pointer().hover(|style| style.opacity(0.85))
                })
                .child(button_label)
                .on_click(cx.listener(|app, _, _, cx| app.retry_keychain_access(cx)));
            dialog = dialog.child(retry_button);
            overlay(dialog)
        }

        fn account_setup_modal(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let editing = self.editing_account.is_some();
            let mut dialog = div()
                .id("account-setup-modal")
                .w(px(760.0))
                .max_h(px(700.0))
                .flex()
                .flex_col()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_5()
                        .py_4()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            div()
                                .text_size(px(16.0))
                                .text_color(colors.ink)
                                .child(if editing { "Edit account" } else { "Connect an IMAP + SMTP account" }),
                        )
                        .child(button(
                            "close-account-setup",
                            "Close",
                            div(),
                            colors,
                            cx.listener(|app, _, _, cx| app.close_account_flow(cx)),
                        )),
                )
                .child(
                    div()
                        .id("account-setup-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .justify_center()
                        .px_5()
                        .py_3()
                        .child(
                            div()
                                .w(px(700.0))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(colors.muted)
                                        .child("Enter the server details from your email administrator. Comms connects to generic IMAP and SMTP servers only."),
                                )
                                .child(section_label("ACCOUNT", colors))
                                .child(two_columns(
                                    form_field("Display name", self.form.display_name.clone(), colors),
                                    form_field("Email address", self.form.email.clone(), colors),
                                ))
                                .child(form_field("Username", self.form.username.clone(), colors))
                                .child(
                                    div()
                                        .flex()
                                        .gap_5()
                                        .child(
                                            div()
                                                .flex_1()
                                                .flex()
                                                .flex_col()
                                                .gap_2()
                                                .child(section_label("INCOMING MAIL · IMAP", colors))
                                                .child(server_fields(
                                                    form_field("Server", self.form.imap_host.clone(), colors),
                                                    form_field("Port", self.form.imap_port.clone(), colors),
                                                ))
                                                .child(form_field(
                                                    if editing { "Password · leave blank to keep current" } else { "Password" },
                                                    self.form.imap_password.clone(),
                                                    colors,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .flex()
                                                .flex_col()
                                                .gap_2()
                                                .child(section_label("OUTGOING MAIL · SMTP", colors))
                                                .child(server_fields(
                                                    form_field("Server", self.form.smtp_host.clone(), colors),
                                                    form_field("Port", self.form.smtp_port.clone(), colors),
                                                ))
                                                .child(form_field("Username", self.form.smtp_username.clone(), colors))
                                                .child(form_field(
                                                    if editing { "Password · leave blank to keep current" } else { "Password · blank uses IMAP password" },
                                                    self.form.smtp_password.clone(),
                                                    colors,
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .py_1()
                                        .text_size(px(10.0))
                                        .text_color(colors.muted)
                                        .child("TLS is required. IMAP 143 and SMTP ports other than 465 use STARTTLS; other IMAP ports and SMTP 465 use TLS on connect. Passwords are saved in macOS Keychain."),
                                )
                                .when_some(self.status.as_ref(), |form, status| {
                                    form.child(status_line(&status.0, status.1, colors))
                                }),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .justify_between()
                        .gap_2()
                        .px_5()
                        .py_4()
                        .border_t_1()
                        .border_color(colors.border)
                        .child(button(
                            "back-from-account-setup",
                            "Back",
                            icon(
                                include_bytes!("../assets/feather/arrow-left.svg"),
                                colors.ink,
                                14.0,
                            ),
                            colors,
                            cx.listener(|app, _, _, cx| app.back_from_account_setup(cx)),
                        ))
                        .child(button(
                            "connect-account",
                            if self.busy {
                                "Connecting…"
                            } else if editing {
                                "Save changes and sync"
                            } else {
                                "Connect and sync"
                            },
                            icon(
                                include_bytes!("../assets/feather/check.svg"),
                                colors.ink,
                                14.0,
                            ),
                            colors,
                            cx.listener(|app, _, _, cx| app.connect_account(cx)),
                        )),
                );
            if self.busy {
                dialog = dialog.child(
                    div()
                        .px_5()
                        .pb_4()
                        .text_size(px(11.0))
                        .text_color(colors.muted)
                        .child("Checking IMAP and SMTP login…"),
                );
            }
            overlay(dialog)
        }

        fn delete_account_confirmation(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let Some(account) = self.pending_delete_account.as_ref() else {
                return div();
            };
            let name = if account.display_name.trim().is_empty() {
                account.email.clone()
            } else {
                account.display_name.clone()
            };
            let dialog = div()
                .id("delete-account-confirmation")
                .w(px(460.0))
                .flex()
                .flex_col()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .child(
                    div()
                        .px_5()
                        .py_4()
                        .border_b_1()
                        .border_color(colors.border)
                        .text_size(px(16.0))
                        .text_color(colors.ink)
                        .child("Delete account?"),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .p_5()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(colors.ink)
                                .child(format!("Remove {name} and its cached inbox from this Mac? Messages on the mail server will remain.")),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(button(
                                    "cancel-delete-account",
                                    "Cancel",
                                    div(),
                                    colors,
                                    cx.listener(|app, _, _, cx| {
                                        app.pending_delete_account = None;
                                        cx.notify();
                                    }),
                                ))
                                .child(button(
                                    "confirm-delete-account",
                                    "Delete",
                                    icon(
                                        include_bytes!("../assets/feather/trash-2.svg"),
                                        colors.ink,
                                        14.0,
                                    ),
                                    colors,
                                    cx.listener(|app, _, _, cx| app.delete_account(cx)),
                                )),
                        ),
                );
            overlay(dialog)
        }

        fn compose_modal(&self, colors: Palette, cx: &mut Context<Self>) -> Div {
            let mut dialog = div()
                .id("compose-modal")
                .w(px(620.0))
                .max_h(px(700.0))
                .flex()
                .flex_col()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface)
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_5()
                        .py_4()
                        .border_b_1()
                        .border_color(colors.border)
                        .child(
                            div()
                                .text_size(px(16.0))
                                .text_color(colors.ink)
                                .child("New message"),
                        )
                        .child(button(
                            "close-compose",
                            "Close",
                            div(),
                            colors,
                            cx.listener(|app, _, _, cx| app.close_compose(cx)),
                        )),
                )
                .child(
                    div()
                        .id("compose-fields")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_5()
                        .child(form_field("To", self.compose.to.clone(), colors))
                        .child(form_field("Subject", self.compose.subject.clone(), colors))
                        .child(form_field("Message", self.compose.body.clone(), colors))
                        .when_some(self.compose_status.as_ref(), |fields, status| {
                            fields.child(status_line(&status.0, status.1, colors))
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .px_5()
                        .py_4()
                        .border_t_1()
                        .border_color(colors.border)
                        .child(button(
                            "send-message",
                            if self.sending { "Sending…" } else { "Send" },
                            icon(
                                include_bytes!("../assets/feather/arrow-up.svg"),
                                colors.ink,
                                14.0,
                            ),
                            colors,
                            cx.listener(|app, _, _, cx| app.send_composed_message(cx)),
                        )),
                );
            if self.sending {
                dialog = dialog.child(
                    div()
                        .px_5()
                        .pb_4()
                        .text_size(px(11.0))
                        .text_color(colors.muted)
                        .child("Sending through the saved SMTP account…"),
                );
            }

            div()
                .absolute()
                .occlude()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .bg(rgba(0x00000070))
                .child(dialog)
        }

        fn connect_account(&mut self, cx: &mut Context<Self>) {
            if self.busy || self.background_syncing {
                return;
            }
            let original_account = self.editing_account.clone();
            let account = match self.form.account(
                cx,
                original_account.as_ref().map(|account| account.id.as_str()),
            ) {
                Ok(account) => account,
                Err(error) => {
                    self.status = Some((error, true));
                    cx.notify();
                    return;
                }
            };
            let (mut imap_password, mut smtp_password) = self.form.take_passwords(cx);
            if original_account.is_none() && imap_password.is_empty() {
                self.status = Some(("Enter your incoming mail password.".to_owned(), true));
                cx.notify();
                return;
            }
            if original_account.is_none() && smtp_password.is_empty() {
                smtp_password = Zeroizing::new(imap_password.as_str().to_owned());
            }

            self.busy = true;
            self.status = Some((
                if original_account.is_some() {
                    "Saving account changes and checking the connection…".to_owned()
                } else {
                    "Checking IMAP and SMTP login…".to_owned()
                },
                false,
            ));
            cx.notify();
            let session_credentials = self.session_credentials.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        if let Some(original) = original_account.as_ref() {
                            if imap_password.is_empty() {
                                imap_password =
                                    session_credentials.load_imap(original).map_err(|error| {
                                        format!("Could not load the saved incoming mail password: {error:#}")
                                    })?;
                            }
                            if smtp_password.is_empty() {
                                smtp_password =
                                    session_credentials.load_smtp(original).map_err(|error| {
                                        format!("Could not load the saved outgoing mail password: {error:#}")
                                    })?;
                            }
                        }
                        let runtime = Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "Could not start the mail connection.".to_owned())?;
                        let sync = runtime
                            .block_on(mail::connect_and_sync(
                                &account,
                                &imap_password,
                                &smtp_password,
                            ))
                            .map_err(|error| format!("Connection failed: {error:#}"))?;
                        session_credentials
                            .save(&account, imap_password.as_str(), smtp_password.as_str())
                            .map_err(|error| {
                                format!("Could not save credentials to Keychain: {error:#}")
                            })?;
                        let store_result = (|| -> anyhow::Result<()> {
                            let mut store = MailStore::open_default()?;
                            store.save_sync(
                                &account,
                                "INBOX",
                                sync.uid_validity,
                                &sync.messages,
                            )?;
                            store.save_mailboxes(&account.id, &sync.mailboxes)
                        })();
                        if let Err(error) = store_result {
                            if original_account.is_none() {
                                let _ = session_credentials.delete(&account);
                            }
                            return Err(format!("Could not save the local inbox: {error:#}"));
                        }
                        Ok::<_, String>((account, sync, imap_password))
                    })
                    .await;
                this.update(cx, |app, cx| app.finish_connection(result, cx))
                    .ok();
            })
            .detach();
        }

        fn finish_connection(
            &mut self,
            result: Result<(AccountSettings, SyncResult, Zeroizing<String>), String>,
            cx: &mut Context<Self>,
        ) {
            self.busy = false;
            match result {
                Ok((account, sync, imap_password)) => {
                    let count = sync.messages.len();
                    self.accounts.retain(|saved| saved.id != account.id);
                    self.accounts.insert(0, account.clone());
                    self.account = Some(account.clone());
                    self.selected_mailbox = MailboxSelection::AllInbox;
                    let mut folders = sync.mailboxes.clone();
                    ensure_inbox_folder(&mut folders);
                    self.mailboxes.insert(account.id.clone(), folders);
                    self.expanded_accounts.insert(account.id.clone());
                    self.messages = MailStore::open_default()
                        .and_then(|store| store.load_all_inbox())
                        .unwrap_or_else(|_| sync.messages.clone());
                    sort_messages_by_date(&mut self.messages);
                    self.messages.truncate(INBOX_PAGE_SIZE);
                    self.selected_message = None;
                    self.selected_body = None;
                    self.selected_loading = false;
                    self.selected_error = None;
                    self.folder_loading = false;
                    self.status = Some((
                        format!(
                            "Connected. Showing {count} of {} inbox messages; {} headers returned.",
                            sync.server_exists, sync.fetch_responses
                        ),
                        false,
                    ));
                    self.account_flow = None;
                    self.editing_account = None;
                    self.showing_settings = true;
                    self.settings_section = SettingsSection::Accounts;
                    self.prefetch_recent_bodies(
                        account,
                        sync.messages,
                        sync.uid_validity,
                        imap_password,
                        cx,
                    );
                }
                Err(error) => self.status = Some((error, true)),
            }
            cx.notify();
        }

        fn close_account_flow(&mut self, cx: &mut Context<Self>) {
            self.account_flow = None;
            self.editing_account = None;
            self.status = None;
            cx.notify();
        }

        fn back_from_account_setup(&mut self, cx: &mut Context<Self>) {
            if self.editing_account.is_some() {
                self.close_account_flow(cx);
            } else {
                self.status = None;
                self.account_flow = Some(AccountFlow::ChooseProtocol);
                cx.notify();
            }
        }

        fn edit_account(&mut self, account: AccountSettings, cx: &mut Context<Self>) {
            self.form = AccountForm::from_account(&account, cx);
            self.editing_account = Some(account);
            self.status = None;
            self.account_flow = Some(AccountFlow::ImapSetup);
            cx.notify();
        }

        fn activate_account(&mut self, account: AccountSettings, cx: &mut Context<Self>) {
            self.account = Some(account.clone());
            self.expanded_accounts.insert(account.id.clone());
            self.select_account_folder(account.id, "INBOX".to_owned(), cx);
        }

        fn delete_account(&mut self, cx: &mut Context<Self>) {
            if self.background_syncing {
                self.status = Some((
                    "Wait for background sync to finish before removing an account.".to_owned(),
                    true,
                ));
                cx.notify();
                return;
            }
            let Some(account) = self.pending_delete_account.take() else {
                return;
            };
            let result = MailStore::open_default().and_then(|mut store| {
                store.delete_account(&account.id)?;
                store.load_accounts()
            });
            match result {
                Ok(accounts) => {
                    self.session_credentials.delete(&account);
                    let removed_active = self
                        .account
                        .as_ref()
                        .is_some_and(|current| current.id == account.id);
                    self.accounts = accounts;
                    self.mailboxes.remove(&account.id);
                    self.expanded_accounts.remove(&account.id);
                    if self
                        .selected_message
                        .as_ref()
                        .is_some_and(|selected| selected.account_id == account.id)
                    {
                        self.selected_message = None;
                        self.selected_body = None;
                        self.selected_loading = false;
                        self.selected_error = None;
                    }
                    if removed_active {
                        self.account = self.accounts.first().cloned();
                    }
                    if matches!(
                        &self.selected_mailbox,
                        MailboxSelection::Account { account_id, .. } if account_id == &account.id
                    ) {
                        self.selected_mailbox = MailboxSelection::AllInbox;
                    }
                    self.reload_selected_messages();
                    self.status = Some(("Account removed from this Mac.".to_owned(), false));
                }
                Err(error) => {
                    self.pending_delete_account = Some(account);
                    self.status = Some((
                        format!("Could not delete the saved account: {error:#}"),
                        true,
                    ));
                }
            }
            cx.notify();
        }

        fn sync_now(&mut self, cx: &mut Context<Self>) {
            if self.busy || self.background_syncing {
                return;
            }
            let Some(account) = self.account.clone() else {
                self.status = Some(("Add an account before syncing.".to_owned(), true));
                cx.notify();
                return;
            };
            self.session_credentials.retry_now(&account);
            self.busy = true;
            self.status = Some(("Syncing recent inbox headers…".to_owned(), false));
            cx.notify();
            let account_for_prefetch = account.clone();
            let account_id = account.id.clone();
            let session_credentials = self.session_credentials.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        let secrets = session_credentials.load(&account).map_err(|error| {
                            format!("Could not read Keychain credentials: {error:#}")
                        })?;
                        let runtime = Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "Could not start the mail connection.".to_owned())?;
                        let sync = runtime
                            .block_on(mail::connect_and_sync(
                                &account,
                                &secrets.imap_password,
                                &secrets.smtp_password,
                            ))
                            .map_err(|error| format!("Sync failed: {error:#}"))?;
                        let mut store = MailStore::open_default()
                            .map_err(|error| format!("Could not open local mail storage: {error:#}"))?;
                        store
                            .save_sync(&account, "INBOX", sync.uid_validity, &sync.messages)
                            .and_then(|()| store.save_mailboxes(&account.id, &sync.mailboxes))
                            .map_err(|error| format!("Could not update the local inbox: {error:#}"))?;
                        Ok::<_, String>((sync, secrets.imap_password))
                    })
                    .await;
                this.update(cx, |app, cx| {
                    app.busy = false;
                    match result {
                        Ok((sync, imap_password)) => {
                            let count = sync.messages.len();
                            let mut folders = sync.mailboxes.clone();
                            ensure_inbox_folder(&mut folders);
                            app.mailboxes.insert(account_id.clone(), folders);
                            if matches!(app.selected_mailbox, MailboxSelection::AllInbox)
                                || matches!(
                                    &app.selected_mailbox,
                                    MailboxSelection::Account { account_id: selected_account, mailbox }
                                        if selected_account == &account_id && mailbox == "INBOX"
                                )
                            {
                                app.reload_selected_messages();
                            }
                            app.status = Some((
                                format!(
                                    "Sync complete. Showing {count} of {} inbox messages; {} headers returned.",
                                    sync.server_exists, sync.fetch_responses
                                ),
                                false,
                            ));
                            app.prefetch_recent_bodies(
                                account_for_prefetch,
                                sync.messages,
                                sync.uid_validity,
                                imap_password,
                                cx,
                            );
                        }
                        Err(error) => app.status = Some((error, true)),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }

        fn keychain_access_issue(&self) -> Option<credentials::KeychainAccessIssue> {
            self.account
                .as_ref()
                .and_then(|account| {
                    self.session_credentials
                        .keychain_access_issue_for(&account.id)
                })
                .or_else(|| {
                    self.accounts.iter().find_map(|account| {
                        self.session_credentials
                            .keychain_access_issue_for(&account.id)
                    })
                })
        }

        fn retry_keychain_access(&mut self, cx: &mut Context<Self>) {
            if self.keychain_access_retrying {
                return;
            }
            let Some(issue) = self.keychain_access_issue() else {
                return;
            };
            let Some(account) = self
                .accounts
                .iter()
                .find(|account| account.id == issue.account_id)
                .cloned()
            else {
                return;
            };

            self.keychain_access_retrying = true;
            self.keychain_access_retry_message = None;
            cx.notify();
            let session_credentials = self.session_credentials.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        session_credentials
                            .retry_keychain_access(&account, issue.protocol)
                            .map_err(|error| format!("{error:#}"))
                    })
                    .await;
                this.update(cx, |app, cx| {
                    app.keychain_access_retrying = false;
                    match result {
                        Ok(()) if app.keychain_access_issue().is_none() => {
                            app.keychain_access_retry_message = None;
                            app.status = Some((
                                "Keychain access restored. Refreshing recent mail…".to_owned(),
                                false,
                            ));
                            app.sync_now(cx);
                        }
                        Ok(()) => {
                            app.keychain_access_retry_message = Some(
                                "Access was restored for this password. Another saved mail password still needs Keychain access."
                                    .to_owned(),
                            );
                        }
                        Err(error) => {
                            app.keychain_access_retry_message =
                                Some(format!("Keychain access is still unavailable: {error}"));
                            app.status = Some((
                                format!("Keychain access retry failed: {error}"),
                                true,
                            ));
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }

        fn sync_all_accounts_in_background(&mut self, cx: &mut Context<Self>) {
            if self.busy
                || self.body_prefetching
                || self.background_syncing
                || self.accounts.is_empty()
            {
                return;
            }
            self.background_syncing = true;
            let active_account_id = self.account.as_ref().map(|account| account.id.clone());
            let mut accounts = self.accounts.clone();
            accounts
                .sort_by_key(|account| active_account_id.as_deref() == Some(account.id.as_str()));
            let session_credentials = self.session_credentials.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        let runtime = Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "Could not start the mail connection.".to_owned())?;
                        let mut store = MailStore::open_default().map_err(|error| {
                            format!("Could not open local mail storage: {error:#}")
                        })?;
                        let mut synced = Vec::new();
                        let mut failures = Vec::new();
                        let mut cache_failures = Vec::new();
                        let account_count = accounts.len();
                        let mut cached_total = 0usize;
                        for (index, account) in accounts.into_iter().enumerate() {
                            let slots_remaining = (MESSAGE_BODY_CACHE_CAPACITY as usize)
                                .saturating_sub(cached_total);
                            let accounts_remaining = account_count.saturating_sub(index).max(1);
                            let account_quota = slots_remaining.div_ceil(accounts_remaining);
                            let account_sync = (|| -> anyhow::Result<(SyncResult, usize, Option<String>)> {
                                let imap_password = session_credentials.load_imap(&account)?;
                                let sync = runtime.block_on(mail::sync_inbox_headers(
                                    &account,
                                    imap_password.as_str(),
                                ))?;
                                store.save_sync(
                                    &account,
                                    "INBOX",
                                    sync.uid_validity,
                                    &sync.messages,
                                )?;
                                store.save_mailboxes(&account.id, &sync.mailboxes)?;
                                let cached_uids = store.cached_message_body_uids(
                                    &account.id,
                                    "INBOX",
                                    sync.uid_validity,
                                )?;
                                let cache_result = if account_quota > 0 {
                                    runtime.block_on(mail::prefetch_recent_message_bodies(
                                        &account,
                                        &imap_password,
                                        sync.uid_validity,
                                        &sync.messages,
                                        account_quota,
                                        |uid| cached_uids.contains(&uid),
                                        |uid, body| {
                                            store.save_message_body(
                                                &account.id,
                                                "INBOX",
                                                sync.uid_validity,
                                                uid,
                                                &body,
                                            )
                                        },
                                    ))
                                } else {
                                    Ok(0)
                                };
                                match cache_result {
                                    Ok(cached) => Ok((sync, cached, None)),
                                    Err(error) => Ok((
                                        sync,
                                        0,
                                        Some(format!("{}: {error:#}", account.email)),
                                    )),
                                }
                            })();
                            match account_sync {
                                Ok((sync, cached, cache_error)) => {
                                    cached_total = cached_total.saturating_add(cached);
                                    synced.push((account.id, sync));
                                    if let Some(error) = cache_error {
                                        cache_failures.push(error);
                                    }
                                }
                                Err(error) => {
                                    failures.push(format!("{}: {error:#}", account.email))
                                }
                            }
                        }
                        Ok::<_, String>((synced, failures, cache_failures))
                    })
                    .await;
                this.update(cx, |app, cx| {
                    app.background_syncing = false;
                    match result {
                        Ok((synced, failures, cache_failures)) => {
                            for (account_id, sync) in &synced {
                                let mut folders = sync.mailboxes.clone();
                                ensure_inbox_folder(&mut folders);
                                app.mailboxes.insert(account_id.clone(), folders);
                            }
                            app.reload_selected_messages();
                            if !failures.is_empty() {
                                app.status = Some((
                                    format!(
                                        "Background sync could not update {} account(s): {}",
                                        failures.len(),
                                        failures.join("; ")
                                    ),
                                    true,
                                ));
                            } else if !cache_failures.is_empty() {
                                app.status = Some((
                                    format!(
                                        "Inbox headers synced, but message caching failed for {} account(s): {}",
                                        cache_failures.len(),
                                        cache_failures.join("; ")
                                    ),
                                    true,
                                ));
                            }
                        }
                        Err(error) => {
                            app.status = Some((format!("Background sync failed: {error}"), true));
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }

        fn prefetch_recent_bodies(
            &mut self,
            account: AccountSettings,
            messages: Vec<MessageSummary>,
            uid_validity: u32,
            imap_password: Zeroizing<String>,
            cx: &mut Context<Self>,
        ) {
            if self.body_prefetching || messages.is_empty() {
                return;
            }
            self.body_prefetching = true;
            self.status = Some((
                "Preparing up to 25 recent messages for instant opening…".to_owned(),
                false,
            ));
            cx.notify();
            let status_account_id = account.id.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        let runtime = Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "Could not start the mail connection.".to_owned())?;
                        let mut store = MailStore::open_default().map_err(|error| {
                            format!("Could not open local mail storage: {error:#}")
                        })?;
                        let cached_uids = store
                            .cached_message_body_uids(&account.id, "INBOX", uid_validity)
                            .map_err(|error| {
                                format!("Could not inspect the local message cache: {error:#}")
                            })?;
                        let cached = runtime
                            .block_on(mail::prefetch_recent_message_bodies(
                                &account,
                                &imap_password,
                                uid_validity,
                                &messages,
                                MESSAGE_BODY_CACHE_CAPACITY as usize,
                                |uid| cached_uids.contains(&uid),
                                |uid, body| {
                                    store.save_message_body(
                                        &account.id,
                                        "INBOX",
                                        uid_validity,
                                        uid,
                                        &body,
                                    )
                                },
                            ))
                            .map_err(|error| {
                                format!("Could not prepare recent message bodies: {error:#}")
                            })?;
                        Ok::<_, String>(cached)
                    })
                    .await;
                this.update(cx, |app, cx| {
                    app.body_prefetching = false;
                    if app
                        .account
                        .as_ref()
                        .is_some_and(|account| account.id == status_account_id)
                    {
                        app.status = Some(match result {
                            Ok(cached) => (
                                format!(
                                    "Cached {cached} recent message bodies for instant opening."
                                ),
                                false,
                            ),
                            Err(error) => {
                                (format!("Recent message cache is incomplete: {error}"), true)
                            }
                        });
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }

        fn select_message(&mut self, message: MessageSummary, cx: &mut Context<Self>) {
            let key = MessageKey::from_message(&message);
            if self.selected_message.as_ref() == Some(&key)
                && (self.selected_loading
                    || self
                        .selected_body
                        .as_ref()
                        .is_some_and(|body| !body.needs_refresh))
            {
                return;
            }
            let Some(account) = self
                .accounts
                .iter()
                .find(|account| account.id == message.account_id)
                .cloned()
            else {
                return;
            };
            self.account = Some(account.clone());
            self.clear_html_selection();

            let cached_body = self.store.as_mut().and_then(|store| {
                store
                    .load_message_body(
                        &account.id,
                        &message.mailbox,
                        message.uid_validity,
                        message.uid,
                    )
                    .ok()
                    .flatten()
            });
            if let Some(mut body) = cached_body {
                if let Some((legacy_html, plain_text)) =
                    mail::cached_html_from_legacy_plain_text(&body.plain_text)
                {
                    if body.html.is_none() {
                        body.html = Some(legacy_html);
                    }
                    // Older cache rows can contain the HTML source in the
                    // plain-text column. Keep the readable fallback useful
                    // while the HTML preview is being prepared.
                    body.plain_text = plain_text;
                }
                self.selected_message = Some(key.clone());
                self.selected_body = Some(body.clone());
                self.selected_html = None;
                self.selected_html_loading = false;
                self.selected_html_error = None;
                self.selected_error = None;
                self.selected_loading = body.needs_refresh;
                if let Some(html) = body.html.clone() {
                    self.start_html_render(key.clone(), html, cx);
                }
                cx.notify();
                if !body.needs_refresh {
                    return;
                }
            } else {
                self.selected_message = Some(key.clone());
                self.selected_body = None;
                self.selected_html = None;
                self.selected_html_loading = false;
                self.selected_html_error = None;
                self.selected_error = None;
                self.selected_loading = true;
                cx.notify();
            }
            let mailbox = message.mailbox.clone();
            let uid = message.uid;
            let uid_validity = message.uid_validity;
            let session_credentials = self.session_credentials.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        let imap_password =
                            session_credentials.load_imap(&account).map_err(|error| {
                                format!("Could not read Keychain credentials: {error:#}")
                            })?;
                        let runtime = Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "Could not start the mail connection.".to_owned())?;
                        let body = runtime
                            .block_on(mail::fetch_message_body(
                                &account,
                                imap_password.as_str(),
                                &mailbox,
                                uid,
                                uid_validity,
                            ))
                            .map_err(|error| format!("Could not open message: {error:#}"))?;
                        if let Ok(mut store) = MailStore::open_default() {
                            let _ = store.save_message_body(
                                &account.id,
                                &mailbox,
                                uid_validity,
                                uid,
                                &body,
                            );
                        }
                        Ok::<_, String>(body)
                    })
                    .await;
                this.update(cx, |app, cx| {
                    if app.selected_message.as_ref() == Some(&key) {
                        app.selected_loading = false;
                        match result {
                            Ok(body) => {
                                app.selected_body = Some(body.clone());
                                if let Some(html) = body.html {
                                    app.start_html_render(key.clone(), html, cx);
                                }
                            }
                            Err(error) => app.selected_error = Some(error),
                        }
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }

        fn start_html_render(&mut self, key: MessageKey, html: String, cx: &mut Context<Self>) {
            self.selected_html = None;
            self.selected_html_text = None;
            self.selected_html_loading = true;
            self.selected_html_error = None;
            let (sender, receiver) = tokio::sync::oneshot::channel();
            let thread = std::thread::Builder::new()
                .name("comms-html-render".to_owned())
                .spawn(move || {
                    email_html::render_email_html(&html, sender);
                });
            if let Err(error) = thread {
                self.selected_html_loading = false;
                self.selected_html_error = Some(format!("Could not start HTML rendering: {error}"));
                cx.notify();
                return;
            }
            cx.spawn(async move |this, cx| {
                let result = match receiver.await {
                    Ok(result) => result.map_err(|error| format!("{error:#}")),
                    Err(error) => Err(format!("HTML rendering stopped: {error}")),
                };
                this.update(cx, |app, cx| {
                    if app.selected_message.as_ref() == Some(&key) {
                        app.selected_html_loading = false;
                        match result {
                            Ok(task) => {
                                app.selected_html = Some(task.rendered);
                                app.observe_html_selection_updates(
                                    key.clone(),
                                    task.selection_updates,
                                    cx,
                                );
                            }
                            Err(error) => {
                                app.selected_html_error = Some(format!("{error:#}"));
                            }
                        }
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }

        fn close_compose(&mut self, cx: &mut Context<Self>) {
            if self.sending {
                return;
            }
            self.showing_compose = false;
            self.compose_status = None;
            self.compose.clear(cx);
            cx.notify();
        }

        fn send_composed_message(&mut self, cx: &mut Context<Self>) {
            if self.sending {
                return;
            }
            let Some(account) = self.account.clone() else {
                self.compose_status =
                    Some(("Add an email account before sending.".to_owned(), true));
                cx.notify();
                return;
            };
            let to = self
                .compose
                .to
                .read_with(cx, |field, _| field.value().trim().to_owned());
            let subject = self
                .compose
                .subject
                .read_with(cx, |field, _| field.value().trim().to_owned());
            let body = self
                .compose
                .body
                .read_with(cx, |field, _| field.value().to_owned());
            if to.is_empty() {
                self.compose_status = Some(("Enter at least one recipient.".to_owned(), true));
                cx.notify();
                return;
            }
            if subject.is_empty() {
                self.compose_status = Some(("Enter a subject.".to_owned(), true));
                cx.notify();
                return;
            }

            self.sending = true;
            self.compose_status =
                Some(("Connecting to the outgoing mail server…".to_owned(), false));
            cx.notify();
            let body = Zeroizing::new(body);
            let session_credentials = self.session_credentials.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        let smtp_password =
                            session_credentials.load_smtp(&account).map_err(|error| {
                                format!("Could not read Keychain credentials: {error:#}")
                            })?;
                        let runtime = Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "Could not start the mail connection.".to_owned())?;
                        runtime
                            .block_on(mail::send_message(
                                &account,
                                smtp_password.as_str(),
                                &to,
                                &subject,
                                body.as_str(),
                            ))
                            .map_err(|error| format!("Could not send message: {error:#}"))
                    })
                    .await;
                this.update(cx, |app, cx| {
                    app.sending = false;
                    match result {
                        Ok(()) => {
                            app.showing_compose = false;
                            app.compose_status = None;
                            app.compose.clear(cx);
                            app.status = Some(("Message sent.".to_owned(), false));
                        }
                        Err(error) => app.compose_status = Some((error, true)),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    impl Render for Comms {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let colors = Palette::for_appearance(window.appearance());
            let keychain_access_issue = self.keychain_access_issue();
            // The sidebar and message list take 640 logical pixels. Render the
            // email body at the full remaining reader width, without margins.
            let html_display_width = (f32::from(window.bounds().size.width) - 640.0).max(1.0);
            let body = div()
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .text_color(colors.ink)
                .bg(colors.background)
                .child(self.sidebar(colors, cx))
                .child(self.mailbox_view(colors, html_display_width, cx));
            let titlebar_drag_active = Rc::clone(&self.titlebar_drag_active);
            let titlebar = div()
                .w_full()
                .h(px(32.0))
                .flex_shrink_0()
                .bg(rgb(0x181818))
                .border_b_1()
                .border_color(rgb(0x303030))
                .on_mouse_down(MouseButton::Left, {
                    let titlebar_drag_active = Rc::clone(&titlebar_drag_active);
                    move |event, window, _| {
                        if event.click_count == 2 {
                            titlebar_drag_active.set(false);
                            window.titlebar_double_click();
                        } else {
                            titlebar_drag_active.set(true);
                        }
                    }
                })
                .on_mouse_up(MouseButton::Left, {
                    let titlebar_drag_active = Rc::clone(&titlebar_drag_active);
                    move |_, _, _| titlebar_drag_active.set(false)
                })
                .on_mouse_move(move |event, window, _| {
                    if titlebar_drag_active.get() && event.pressed_button == Some(MouseButton::Left)
                    {
                        titlebar_drag_active.set(false);
                        window.start_window_move();
                    }
                });
            let blurred_app = div()
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(0x181818))
                .when(keychain_access_issue.is_some(), |app| app.blur(px(5.0)))
                .child(titlebar)
                .child(body);
            let mut root = div().size_full().child(blurred_app);
            if self.showing_settings {
                root = root.child(self.settings_modal(colors, cx));
            }
            match self.account_flow {
                Some(AccountFlow::ChooseProtocol) => {
                    root = root.child(self.add_account_chooser(colors, cx));
                }
                Some(AccountFlow::ImapSetup) => {
                    root = root.child(self.account_setup_modal(colors, cx));
                }
                Some(AccountFlow::JmapUnavailable) => {
                    root = root.child(self.jmap_unavailable_modal(colors, cx));
                }
                None => {}
            }
            if self.pending_delete_account.is_some() {
                root = root.child(self.delete_account_confirmation(colors, cx));
            }
            if self.showing_compose {
                root = root.child(self.compose_modal(colors, cx));
            }
            if let Some(issue) = keychain_access_issue {
                root = root.child(self.keychain_access_modal(issue, colors, cx));
            }
            root
        }
    }

    #[derive(Clone, Copy)]
    struct Palette {
        background: gpui::Rgba,
        surface: gpui::Rgba,
        sidebar: gpui::Rgba,
        sidebar_ink: gpui::Rgba,
        sidebar_muted: gpui::Rgba,
        sidebar_selected: gpui::Rgba,
        sidebar_hover: gpui::Rgba,
        ink: gpui::Rgba,
        muted: gpui::Rgba,
        border: gpui::Rgba,
        selected: gpui::Rgba,
        hover: gpui::Rgba,
    }

    impl Palette {
        fn for_appearance(appearance: WindowAppearance) -> Self {
            match appearance {
                WindowAppearance::Dark | WindowAppearance::VibrantDark => Self {
                    background: rgb(0x111111),
                    surface: rgb(0x171717),
                    sidebar: rgb(0x181818),
                    sidebar_ink: rgb(0xf4f4f4),
                    sidebar_muted: rgb(0x9a9a9a),
                    sidebar_selected: rgb(0x292929),
                    sidebar_hover: rgb(0x242424),
                    ink: rgb(0xf4f4f4),
                    muted: rgb(0x9a9a9a),
                    border: rgb(0x303030),
                    selected: rgb(0x292929),
                    hover: rgb(0x242424),
                },
                WindowAppearance::Light | WindowAppearance::VibrantLight => Self {
                    background: rgb(0xffffff),
                    surface: rgb(0xffffff),
                    sidebar: rgb(0x181818),
                    sidebar_ink: rgb(0xf4f4f4),
                    sidebar_muted: rgb(0x9a9a9a),
                    sidebar_selected: rgb(0x292929),
                    sidebar_hover: rgb(0x242424),
                    ink: rgb(0x181818),
                    muted: rgb(0x686868),
                    border: rgb(0xe5e5e5),
                    selected: rgb(0xececec),
                    hover: rgb(0xf0f0f0),
                },
            }
        }
    }

    fn ensure_inbox_folder(folders: &mut Vec<MailboxFolder>) {
        if !folders
            .iter()
            .any(|folder| folder.mailbox.eq_ignore_ascii_case("INBOX"))
        {
            folders.insert(
                0,
                MailboxFolder {
                    mailbox: "INBOX".to_owned(),
                    label: "Inbox".to_owned(),
                },
            );
        }
    }

    fn sort_messages_by_date(messages: &mut [MessageSummary]) {
        messages.sort_by_key(|message| {
            std::cmp::Reverse(mailparse::dateparse(&message.date).unwrap_or_default())
        });
    }

    fn folder_icon(label: &str) -> &'static [u8] {
        match label.to_ascii_lowercase().as_str() {
            "inbox" => include_bytes!("../assets/feather/inbox.svg"),
            "spam" | "junk" => include_bytes!("../assets/feather/alert-circle.svg"),
            "trash" => include_bytes!("../assets/feather/trash-2.svg"),
            _ => include_bytes!("../assets/feather/mail.svg"),
        }
    }

    fn parse_port(value: &str, protocol: &str) -> Result<u16, String> {
        value
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| format!("Enter a valid {protocol} port from 1 to 65535."))
    }

    fn sender_display_name(sender: &str) -> &str {
        sender
            .strip_suffix('>')
            .and_then(|sender| sender.rsplit_once(" <"))
            .map(|(name, _)| name.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or(sender)
            .trim()
    }

    fn format_message_date(date_header: &str) -> String {
        let Ok(timestamp) = mailparse::dateparse(date_header) else {
            return String::new();
        };
        let Some(message_date) =
            DateTime::<Utc>::from_timestamp(timestamp, 0).map(|date| date.with_timezone(&Local))
        else {
            return String::new();
        };
        let today = Local::now();

        if message_date.date_naive() == today.date_naive() {
            message_date.format("%H:%M").to_string()
        } else if message_date.year() == today.year() {
            format!("{} {}", message_date.format("%b"), message_date.day())
        } else {
            format!(
                "{} {}, {}",
                message_date.format("%b"),
                message_date.day(),
                message_date.year()
            )
        }
    }

    fn icon(data: &'static [u8], color: gpui::Rgba, size: f32) -> impl IntoElement {
        svg().data(data).size(px(size)).text_color(color)
    }

    fn button(
        id: &'static str,
        label: &'static str,
        icon: impl IntoElement,
        colors: Palette,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .tab_index(0)
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .text_size(px(13.0))
            .text_color(colors.ink)
            .hover(|style| style.bg(colors.hover))
            .cursor_pointer()
            .child(icon)
            .child(label)
            .on_click(on_click)
    }

    fn overlay(child: impl IntoElement) -> Div {
        div()
            .absolute()
            .occlude()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .bg(rgba(0x00000070))
            .child(child)
    }

    fn settings_nav_item(
        id: &'static str,
        label: &'static str,
        selected: bool,
        colors: Palette,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .aria_selected(selected)
            .tab_index(0)
            .w_full()
            .px_3()
            .py_2()
            .rounded_md()
            .text_size(px(13.0))
            .text_color(colors.ink)
            .when(selected, |item| item.bg(colors.selected))
            .when(!selected, |item| item.hover(|style| style.bg(colors.hover)))
            .cursor_pointer()
            .child(label)
            .on_click(on_click)
    }

    fn compact_action(
        id: String,
        label: &'static str,
        icon_data: Option<&'static [u8]>,
        colors: Palette,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let mut action = div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .tab_index(0)
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .text_size(px(11.0))
            .text_color(colors.ink)
            .hover(|style| style.bg(colors.hover))
            .cursor_pointer();
        if let Some(data) = icon_data {
            action = action.child(icon(data, colors.ink, 12.0));
        }
        action.child(label).on_click(on_click)
    }

    fn protocol_option(
        id: &'static str,
        label: &'static str,
        description: &'static str,
        icon_data: &'static [u8],
        colors: Palette,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .tab_index(0)
            .w_full()
            .flex()
            .items_center()
            .gap_3()
            .p_4()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .hover(|style| style.bg(colors.hover))
            .cursor_pointer()
            .child(icon(icon_data, colors.ink, 18.0))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .text_color(colors.ink)
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(colors.muted)
                            .child(description),
                    ),
            )
            .on_click(on_click)
    }

    fn empty_state(title: &str, detail: &str, colors: Palette) -> Div {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                div()
                    .max_w(px(400.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_size(px(20.0))
                            .text_color(colors.ink)
                            .child(title.to_owned()),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(colors.muted)
                            .text_center()
                            .child(detail.to_owned()),
                    ),
            )
    }

    fn loading_message_state(colors: Palette) -> Div {
        let spinner = svg()
            .data(include_bytes!("../assets/feather/loader.svg"))
            .size(px(20.0))
            .text_color(colors.muted)
            .with_animation(
                "message-body-loader",
                Animation::new(Duration::from_millis(900))
                    .repeat()
                    .with_max_fps(24.0),
                |icon, progress| {
                    icon.with_transformation(Transformation::rotate(radians(
                        std::f32::consts::TAU * progress,
                    )))
                },
            );
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(spinner)
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(colors.muted)
                            .child("Loading message…"),
                    ),
            )
    }

    fn loading_status_row(
        colors: Palette,
        message: &'static str,
        animation_id: &'static str,
    ) -> Div {
        div()
            .flex()
            .items_center()
            .gap_2()
            .pb_3()
            .text_size(px(12.0))
            .text_color(colors.muted)
            .child(
                svg()
                    .data(include_bytes!("../assets/feather/loader.svg"))
                    .size(px(14.0))
                    .text_color(colors.muted)
                    .with_animation(
                        animation_id,
                        Animation::new(Duration::from_millis(900))
                            .repeat()
                            .with_max_fps(24.0),
                        |icon, progress| {
                            icon.with_transformation(Transformation::rotate(radians(
                                std::f32::consts::TAU * progress,
                            )))
                        },
                    ),
            )
            .child(message)
    }

    fn section_label(label: &'static str, colors: Palette) -> Div {
        div()
            .pt_2()
            .text_size(px(10.0))
            .text_color(colors.muted)
            .child(label)
    }

    fn form_field(label: &'static str, field: Entity<TextField>, colors: Palette) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(colors.muted)
                    .child(label),
            )
            .child(field)
    }

    fn two_columns(first: Div, second: Div) -> Div {
        div()
            .flex()
            .gap_3()
            .child(first.flex_1())
            .child(second.flex_1())
    }

    fn server_fields(first: Div, second: Div) -> Div {
        div()
            .flex()
            .gap_3()
            .child(first.flex_1())
            .child(second.w(px(100.0)))
    }

    fn status_line(message: &str, is_error: bool, colors: Palette) -> Div {
        let color = if is_error {
            rgb(0xb42318)
        } else {
            colors.muted
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_5()
            .py_2()
            .text_size(px(12.0))
            .text_color(color)
            .child(icon(
                if is_error {
                    include_bytes!("../assets/feather/alert-circle.svg")
                } else {
                    include_bytes!("../assets/feather/check.svg")
                },
                color,
                14.0,
            ))
            .child(message.to_owned())
    }

    pub fn run() {
        gpui_platform::application()
            .with_activation_policy(gpui::ActivationPolicy::Regular)
            .with_quit_mode(QuitMode::LastWindowClosed)
            .run(|cx: &mut App| {
                set_bundle_icon();
                let bounds = Bounds {
                    origin: point(px(120.0), px(80.0)),
                    size: size(px(1180.0), px(760.0)),
                };
                cx.spawn(async move |cx| {
                    cx.update(|cx| {
                        let _window = cx
                            .open_window(
                                WindowOptions {
                                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                                    titlebar: Some(TitlebarOptions {
                                        appears_transparent: true,
                                        ..Default::default()
                                    }),
                                    app_owns_titlebar_drag: true,
                                    ..WindowOptions::default()
                                },
                                |_, cx| cx.new(|cx| Comms::new(cx)),
                            )
                            .unwrap();
                        cx.activate(true);
                    });
                })
                .detach();
            });
    }

    fn set_bundle_icon() {
        let Some(icon_path) = std::env::current_exe()
            .ok()
            .and_then(|executable| {
                executable
                    .parent()?
                    .parent()
                    .map(|contents| contents.join("Resources/Comms.icns"))
            })
            .filter(|path| path.is_file())
        else {
            return;
        };

        let path = NSString::from_str(&icon_path.to_string_lossy());
        let Some(icon) = (unsafe { NSImage::initWithContentsOfFile(NSImage::alloc(), &path) })
        else {
            return;
        };
        let app = NSApplication::sharedApplication(
            MainThreadMarker::new().expect("GPUI app callback runs on the main thread"),
        );
        unsafe { app.setApplicationIconImage(Some(&icon)) };
    }
}

#[cfg(target_os = "macos")]
fn main() {
    app::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("Comms currently supports macOS only.");
}
