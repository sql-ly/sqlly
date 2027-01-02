//! The Oracle section of the connection forms: the session role, proxy user,
//! external sign-in, TLS and wallet settings, edition and session tags of
//! [`OracleConnectionOptions`], and a picker for the aliases in this
//! machine's `tnsnames.ora` files. The connection editor and the connection
//! manager each hold one [`OracleForm`], tell it the engine, and let it finish
//! the profile they built ([`OracleForm::apply`]).
//!
//! Nothing here is a secret. The password stays in the host form's own field.

#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use gpui::Task;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, IntoElement, Render, Subscription, Window, div,
    prelude::*, px,
};
#[cfg(not(target_arch = "wasm32"))]
use gpui_component::Disableable as _;
#[cfg(not(target_arch = "wasm32"))]
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
#[cfg(not(target_arch = "wasm32"))]
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::select::{Select, SelectEvent, SelectState};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_core::TnsEntry;
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DatabaseType, OracleConnectionOptions,
    OracleSessionRole, SecretRef,
};

use crate::theme::Theme;

/// How long typing in the TNS_ADMIN field rests before its folder is read.
#[cfg(not(target_arch = "wasm32"))]
const ALIAS_SEARCH_DELAY: Duration = Duration::from_millis(300);

/// A text field of the section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Field {
    TnsAdmin,
    ProxyUser,
    WalletDir,
    Edition,
    ClientIdentifier,
    Module,
    Action,
}

impl Field {
    pub(crate) const ALL: [Field; 7] = [
        Field::TnsAdmin,
        Field::ProxyUser,
        Field::WalletDir,
        Field::Edition,
        Field::ClientIdentifier,
        Field::Module,
        Field::Action,
    ];

    /// Example text, technical forms only.
    fn example(self) -> &'static str {
        match self {
            Field::TnsAdmin => "/opt/oracle/network/admin",
            Field::ProxyUser => "HR",
            Field::WalletDir => "/opt/oracle/wallet",
            Field::Edition => "ORA$BASE",
            Field::ClientIdentifier | Field::Action => "",
            Field::Module => "SQLLY",
        }
    }

    fn label(self) -> String {
        crate::localization::text(match self {
            Field::TnsAdmin => "connections.editor.oracle.tns_admin_label",
            Field::ProxyUser => "connections.editor.oracle.proxy_user_label",
            Field::WalletDir => "connections.editor.oracle.wallet_dir_label",
            Field::Edition => "connections.editor.oracle.edition_label",
            Field::ClientIdentifier => "connections.editor.oracle.client_identifier_label",
            Field::Module => "connections.editor.oracle.module_label",
            Field::Action => "connections.editor.oracle.action_label",
        })
    }
}

/// What the section holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OracleDraft {
    pub(crate) role: OracleSessionRole,
    pub(crate) use_tcps: bool,
    pub(crate) dn_match: bool,
    pub(crate) external_auth: bool,
    text: [String; Field::ALL.len()],
}

impl OracleDraft {
    pub(crate) fn load(options: Option<&OracleConnectionOptions>) -> Self {
        let Some(options) = options.cloned() else {
            return Self::default();
        };
        Self {
            role: options.session_role,
            use_tcps: options.use_tcps,
            dn_match: options.ssl_server_dn_match,
            external_auth: options.external_auth,
            text: [
                options.tns_admin,
                options.proxy_user,
                options.wallet_dir,
                options.edition,
                options.client_identifier,
                options.module,
                options.action,
            ]
            .map(Option::unwrap_or_default),
        }
    }

    pub(crate) fn get(&self, field: Field) -> &str {
        &self.text[field as usize]
    }

    pub(crate) fn set(&mut self, field: Field, value: impl Into<String>) {
        self.text[field as usize] = value.into();
    }

    /// TLS starts out checking the server's name; without TLS there is no
    /// certificate to check.
    fn set_tcps(&mut self, on: bool) {
        self.use_tcps = on;
        self.dn_match = on;
    }

    /// The options to save, or `None` when nothing was set.
    pub(crate) fn options(&self) -> Option<OracleConnectionOptions> {
        let text = |field: Field| Some(self.get(field).to_string());
        OracleConnectionOptions {
            session_role: self.role,
            proxy_user: text(Field::ProxyUser),
            edition: text(Field::Edition),
            tns_admin: text(Field::TnsAdmin),
            wallet_dir: text(Field::WalletDir),
            use_tcps: self.use_tcps,
            ssl_server_dn_match: self.dn_match,
            external_auth: self.external_auth,
            client_identifier: text(Field::ClientIdentifier),
            module: text(Field::Module),
            action: text(Field::Action),
        }
        .normalized()
    }

    pub(crate) fn apply(&self, profile: &mut ConnectionProfile) {
        profile.oracle_options = self.options();
        if self.external_auth {
            // The fields are hidden, so whatever they held is not kept.
            profile.authentication = AuthenticationType::SqlLogin {
                username: String::new(),
                secret_ref: SecretRef::empty_in_memory(),
            };
        }
    }
}

/// `PROD — rac1.corp:2484/sales · TCPS · +1`: the alias, its first address
/// and service, and how many more addresses it lists.
#[cfg(not(target_arch = "wasm32"))]
fn alias_label(entry: &TnsEntry) -> String {
    let mut label = entry.alias.clone();
    if let Some(host) = entry.primary_host() {
        label.push_str(&format!(
            " — {host}:{}",
            entry.primary_port().unwrap_or(1521)
        ));
        if let Some(service) = entry.service_name.as_ref().or(entry.sid.as_ref()) {
            label.push_str(&format!("/{service}"));
        }
    }
    if entry.is_tcps {
        label.push_str(" · TCPS");
    }
    if entry.addresses.len() > 1 {
        label.push_str(&format!(" · +{}", entry.addresses.len() - 1));
    }
    label
}

pub(crate) enum OracleFormEvent {
    Changed,
    /// A `tnsnames.ora` alias was picked. The host form puts it in its Server
    /// field and clears the Database field; this section already holds the
    /// folder it came from.
    AliasChosen(String),
}

pub(crate) struct OracleForm {
    /// `None` for every other engine.
    draft: Option<OracleDraft>,
    inputs: Vec<Entity<InputState>>,
    role_select: Entity<SelectState<Vec<String>>>,
    role_stale: bool,
    #[cfg(not(target_arch = "wasm32"))]
    aliases: Vec<TnsEntry>,
    /// Set while the `tnsnames.ora` files are read off the UI thread.
    #[cfg(not(target_arch = "wasm32"))]
    alias_search: Option<Task<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    folder_prompt: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OracleFormEvent> for OracleForm {}

impl OracleForm {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let mut inputs = Vec::new();
        for field in Field::ALL {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(field.example()));
            subscriptions.push(cx.subscribe(
                &input,
                move |this: &mut Self, state, event: &InputEvent, cx| {
                    if let InputEvent::Change = event {
                        let value = state.read(cx).value().to_string();
                        // A programmatic load writes the draft first, so its
                        // echo changes nothing.
                        if let Some(draft) = this.draft.as_mut()
                            && draft.get(field) != value
                        {
                            draft.set(field, value);
                            #[cfg(not(target_arch = "wasm32"))]
                            if field == Field::TnsAdmin {
                                this.find_aliases(ALIAS_SEARCH_DELAY, cx);
                            }
                            this.changed(cx);
                        }
                    }
                },
            ));
            inputs.push(input);
        }
        let role_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        subscriptions.push(cx.subscribe(
            &role_select,
            |this: &mut Self, select, _: &SelectEvent<Vec<String>>, cx| {
                let row = crate::connection_editor::select_row(&select, cx);
                if let Some(draft) = this.draft.as_mut()
                    && let Some(role) = row.and_then(|row| OracleSessionRole::ALL.get(row))
                    && draft.role != *role
                {
                    draft.role = *role;
                    this.changed(cx);
                }
            },
        ));
        subscriptions.push(
            cx.observe_global_in::<crate::localization::LocalizationChanged>(
                window,
                |this, _window, cx| {
                    this.role_stale = true;
                    cx.notify();
                },
            ),
        );
        Self {
            draft: None,
            inputs,
            role_select,
            role_stale: true,
            #[cfg(not(target_arch = "wasm32"))]
            aliases: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            alias_search: None,
            #[cfg(not(target_arch = "wasm32"))]
            folder_prompt: None,
            _subscriptions: subscriptions,
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(OracleFormEvent::Changed);
        cx.notify();
    }

    /// Whether the host form hides its user name and password.
    pub(crate) fn external_auth(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.external_auth)
    }

    /// Follow the host's engine. Oracle keeps what was typed; any other
    /// engine clears the section.
    pub(crate) fn set_engine(
        &mut self,
        engine: DatabaseType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.draft.is_some() != (engine == DatabaseType::Oracle) {
            self.fill(engine, None, window, cx);
        }
    }

    /// Show `options`, from a saved profile or a pasted connection string.
    pub(crate) fn fill(
        &mut self,
        engine: DatabaseType,
        options: Option<&OracleConnectionOptions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.folder_prompt = None;
        }
        self.draft = (engine == DatabaseType::Oracle).then(|| OracleDraft::load(options));
        self.role_stale = true;
        let draft = self.draft.clone().unwrap_or_default();
        for (field, input) in Field::ALL.into_iter().zip(&self.inputs) {
            let value = draft.get(field).to_string();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.draft.is_some() {
            self.find_aliases(Duration::ZERO, cx);
        } else {
            self.aliases.clear();
            self.alias_search = None;
        }
        cx.notify();
    }

    /// Finish `profile` with this section's values. Does nothing for any
    /// other engine.
    pub(crate) fn apply(&self, profile: &mut ConnectionProfile) {
        if let Some(draft) = &self.draft {
            draft.apply(profile);
        }
    }

    pub(crate) fn fingerprint(&self) -> String {
        self.draft
            .as_ref()
            .and_then(OracleDraft::options)
            .and_then(|options| serde_json::to_string(&options).ok())
            .unwrap_or_default()
    }

    /// Read the `tnsnames.ora` files in the background after `delay`. A newer
    /// search replaces a running one.
    #[cfg(not(target_arch = "wasm32"))]
    fn find_aliases(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let Some(draft) = &self.draft else {
            return;
        };
        let folder = draft.get(Field::TnsAdmin).trim().to_string();
        self.alias_search = Some(cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let aliases = cx
                .background_executor()
                .spawn(async move {
                    let folder = (!folder.is_empty())
                        .then(|| sqlly_core::oracle_tns::expand_directory(&folder));
                    sqlly_core::discover_tns_entries(folder.as_deref())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.alias_search = None;
                this.aliases = aliases;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Take a picked alias: keep the folder it came from, so the connection
    /// finds it again whatever `TNS_ADMIN` the app runs with.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn choose_alias(
        &mut self,
        entry: &TnsEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(folder) = entry.source_file.as_deref().and_then(Path::parent) {
            self.set_field(
                Field::TnsAdmin,
                folder.to_string_lossy().into_owned(),
                window,
                cx,
            );
        }
        if let Some(draft) = self.draft.as_mut() {
            // The alias decides the protocol.
            draft.use_tcps = false;
            draft.dn_match = false;
        }
        cx.emit(OracleFormEvent::AliasChosen(entry.alias.clone()));
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn set_field(
        &mut self,
        field: Field,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = self.draft.as_mut() {
            draft.set(field, value.clone());
        }
        self.inputs[field as usize].update(cx, |state, cx| state.set_value(value, window, cx));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn browse_folder(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                crate::localization::text("connections.editor.oracle.browse_folder_prompt").into(),
            ),
        });
        self.folder_prompt = Some(cx.spawn_in(window, async move |this, cx| {
            let path = match rx.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.folder_prompt = None;
                if let Some(path) = path {
                    crate::sandbox_access::remember(&path);
                    this.set_field(field, path.to_string_lossy().into_owned(), window, cx);
                    if field == Field::TnsAdmin {
                        this.find_aliases(Duration::ZERO, cx);
                    }
                    this.changed(cx);
                }
            });
        }));
    }

    fn sync_role(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.role_stale = false;
        let Some(draft) = &self.draft else {
            return;
        };
        let row = OracleSessionRole::ALL
            .iter()
            .position(|role| *role == draft.role);
        let labels: Vec<String> = OracleSessionRole::ALL
            .iter()
            .map(|role| match role {
                OracleSessionRole::Normal => {
                    crate::localization::text("connections.editor.oracle.role_normal")
                }
                role => role.label().to_string(),
            })
            .collect();
        self.role_select.update(cx, |state, cx| {
            state.set_items(labels, window, cx);
            state.set_selected_index(row.map(gpui_component::IndexPath::new), window, cx);
        });
    }

    fn labeled(label: String, control: impl IntoElement) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(px(Theme::scaled(4.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(label),
            )
            .child(control)
            .into_any_element()
    }

    fn note(key: &'static str) -> AnyElement {
        div()
            .text_size(px(Theme::font_size_ratio(0.85)))
            .text_color(Theme::text_dim())
            .whitespace_normal()
            .child(crate::localization::text(key))
            .into_any_element()
    }

    fn pair(left: AnyElement, right: AnyElement) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .gap(px(Theme::scaled(8.0)))
            .child(left)
            .child(right)
            .into_any_element()
    }

    fn text_row(&self, field: Field) -> AnyElement {
        Self::labeled(field.label(), Input::new(&self.inputs[field as usize]))
    }

    #[cfg(target_arch = "wasm32")]
    fn folder_row(&self, field: Field, _cx: &mut Context<Self>) -> AnyElement {
        self.text_row(field)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn folder_row(&self, field: Field, cx: &mut Context<Self>) -> AnyElement {
        let control = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.inputs[field as usize])),
            )
            .child(
                Button::new(("oracle-browse", field as usize))
                    .outline()
                    .label(crate::localization::text(
                        "connections.editor.oracle.browse_button",
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.browse_folder(field, window, cx);
                    })),
            );
        Self::labeled(field.label(), control)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn alias_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let searching = self.alias_search.is_some();
        let entries = self.aliases.clone();
        let this = cx.entity();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(
                Button::new("oracle-pick-alias")
                    .outline()
                    .disabled(entries.is_empty())
                    .label(crate::localization::text(if searching {
                        "connections.editor.oracle.alias_searching"
                    } else if entries.is_empty() {
                        "connections.editor.oracle.alias_none"
                    } else {
                        "connections.editor.oracle.alias_pick"
                    }))
                    .dropdown_menu(move |menu, _window, cx| {
                        crate::tooltip::menu_opened(cx);
                        cx.on_release(|_, cx| crate::tooltip::menu_closed(cx))
                            .detach();
                        // An Oracle shop's file can list hundreds.
                        let mut menu = menu.scrollable(true).max_h(px(Theme::scaled(320.0)));
                        for entry in &entries {
                            let target = this.clone();
                            let picked = entry.clone();
                            menu = menu.item(PopupMenuItem::new(alias_label(entry)).on_click(
                                move |_, window, app| {
                                    target.update(app, |form, cx| {
                                        form.choose_alias(&picked, window, cx);
                                    });
                                },
                            ));
                        }
                        menu
                    }),
            )
            .child(
                Button::new("oracle-search-aliases")
                    .outline()
                    .disabled(searching)
                    .label(crate::localization::text(
                        "connections.editor.oracle.alias_search_again",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.find_aliases(Duration::ZERO, cx);
                    })),
            )
            .into_any_element()
    }

    fn check_row(
        id: &'static str,
        label: &'static str,
        checked: bool,
        cx: &mut Context<Self>,
        set: fn(&mut OracleDraft, bool),
    ) -> AnyElement {
        Checkbox::new(id)
            .checked(checked)
            .label(crate::localization::text(label))
            .tab_stop(true)
            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                if let Some(draft) = this.draft.as_mut() {
                    set(draft, *checked);
                }
                this.changed(cx);
            }))
            .into_any_element()
    }
}

impl Render for OracleForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.role_stale {
            self.sync_role(window, cx);
        }
        let body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .text_color(Theme::text());
        let Some(draft) = self.draft.clone() else {
            return body;
        };
        #[cfg(not(target_arch = "wasm32"))]
        let body = body.child(self.alias_row(cx));
        let mut rows = vec![
            self.folder_row(Field::TnsAdmin, cx),
            Self::note("connections.editor.oracle.tns_admin_note"),
            Self::check_row(
                "oracle-external-auth",
                "connections.editor.oracle.external_auth_label",
                draft.external_auth,
                cx,
                |draft, on| draft.external_auth = on,
            ),
        ];
        if draft.external_auth {
            rows.push(Self::note("connections.editor.oracle.external_auth_note"));
        }
        rows.push(Self::pair(
            Self::labeled(
                crate::localization::text("connections.editor.oracle.role_label"),
                Select::new(&self.role_select),
            ),
            self.text_row(Field::ProxyUser),
        ));
        rows.push(Self::check_row(
            "oracle-tcps",
            "connections.editor.oracle.tcps_label",
            draft.use_tcps,
            cx,
            OracleDraft::set_tcps,
        ));
        rows.push(Self::check_row(
            "oracle-dn-match",
            "connections.editor.oracle.dn_match_label",
            draft.dn_match,
            cx,
            |draft, on| draft.dn_match = on,
        ));
        rows.push(Self::note("connections.editor.oracle.tcps_note"));
        rows.push(self.folder_row(Field::WalletDir, cx));
        rows.push(Self::note("connections.editor.oracle.wallet_note"));
        rows.push(Self::pair(
            self.text_row(Field::Edition),
            self.text_row(Field::ClientIdentifier),
        ));
        rows.push(Self::pair(
            self.text_row(Field::Module),
            self.text_row(Field::Action),
        ));
        body.children(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_indexes_match_their_place_in_the_list() {
        for (index, field) in Field::ALL.into_iter().enumerate() {
            assert_eq!(field as usize, index, "{field:?}");
        }
    }

    #[test]
    fn every_option_survives_opening_and_saving() {
        let options = OracleConnectionOptions {
            session_role: OracleSessionRole::Sysdg,
            proxy_user: Some("hr".into()),
            edition: Some("E2".into()),
            tns_admin: Some("/tns".into()),
            wallet_dir: Some("/wallet".into()),
            use_tcps: true,
            ssl_server_dn_match: true,
            external_auth: true,
            client_identifier: Some("me".into()),
            module: Some("m".into()),
            action: Some("a".into()),
        };
        assert_eq!(OracleDraft::load(Some(&options)).options(), Some(options));
        assert_eq!(OracleDraft::load(None).options(), None);
    }

    #[test]
    fn tcps_starts_with_the_name_check_and_takes_it_along() {
        let mut draft = OracleDraft::default();
        draft.set_tcps(true);
        assert!(draft.use_tcps && draft.dn_match);
        draft.set_tcps(false);
        assert_eq!(draft.options(), None);
    }

    #[test]
    fn external_sign_in_drops_the_user_and_password() {
        let mut profile = ConnectionProfile::sql_login("o", "db", "scott", {
            let mut secret = SecretRef::empty_in_memory();
            secret.key = "tiger".into();
            secret
        });
        profile.database_type = DatabaseType::Oracle;
        let mut draft = OracleDraft::default();
        draft.apply(&mut profile);
        assert_eq!(profile.authentication.username(), Some("scott"));
        draft.external_auth = true;
        draft.apply(&mut profile);
        assert_eq!(profile.authentication.username(), Some(""));
        assert_eq!(profile.authentication.secret_ref().unwrap().key, "");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn alias_labels_show_where_the_alias_goes() {
        let entries = sqlly_core::parse_tnsnames(
            "RAC=(DESCRIPTION=(ADDRESS=(PROTOCOL=TCPS)(HOST=a)(PORT=2484))(ADDRESS=(PROTOCOL=TCPS)(HOST=b)(PORT=2484))(CONNECT_DATA=(SERVICE_NAME=s)))\nOLD=(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=h))(CONNECT_DATA=(SID=X)))",
        );
        assert_eq!(alias_label(&entries[0]), "RAC — a:2484/s · TCPS · +1");
        assert_eq!(alias_label(&entries[1]), "OLD — h:1521/X");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_folder_goes_only_to_the_connection_it_was_chosen_for(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let (form, cx) = cx.add_window_view(OracleForm::new);
        for (switches, expected) in [(false, "/wallets/a"), (true, "")] {
            form.update_in(cx, |form, window, cx| {
                form.fill(DatabaseType::Oracle, None, window, cx);
                form.browse_folder(Field::WalletDir, window, cx);
                if switches {
                    form.fill(DatabaseType::Oracle, None, window, cx);
                }
            });
            cx.run_until_parked();
            cx.simulate_path_prompt_response(|_| Some(vec!["/wallets/a".into()]));
            cx.run_until_parked();
            form.read_with(cx, |form, cx| {
                let input = &form.inputs[Field::WalletDir as usize];
                assert_eq!(input.read(cx).value().as_ref(), expected);
            });
        }
    }
}
