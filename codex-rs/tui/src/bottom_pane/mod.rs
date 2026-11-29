//! The bottom pane is the interactive footer of the chat UI.
//!
//! The pane owns the [`ChatComposer`] (editable prompt input) and a stack of transient
//! [`BottomPaneView`]s (popups/modals) that temporarily replace the composer for focused
//! interactions like selection lists. Centered views retain earlier views as a backdrop,
//! while input remains routed exclusively to the top of the stack.
//! Modal insertion, replacement, and dismissal invalidate pending key chords, including when a
//! deferred prompt appears or an approval queue advances without changing keymap contexts.
//!
//! Input routing is layered: `BottomPane` decides which local surface receives a key (view vs
//! composer), while higher-level intent such as "interrupt" or "quit" is decided by the parent
//! widget (`ChatWidget`). This split matters for Ctrl+C/Ctrl+D: the bottom pane gives the active
//! view the first chance to consume Ctrl+C (typically to dismiss itself), then lets an active
//! composer history search consume Ctrl+C as cancellation, and `ChatWidget` may treat an unhandled
//! Ctrl+C as an interrupt or as the first press of a double-press quit shortcut.
//!
//! Some UI is time-based rather than input-based, such as the transient "press again to quit"
//! hint. The pane schedules redraws so those hints can expire even when the UI is otherwise idle.
//! Inline banners sit above the composer. Number shortcuts apply only to an empty, idle composer;
//! drafts, paste bursts, and active dialogs keep their normal input routing.
//! Owned transcripts separate activity from the transcript and reserve their shared hint row
//! below activity and previews, above the composer. Disabling composer input dismisses transient
//! searches and restores the draft they temporarily replaced.
pub(crate) use chat_composer::CommandPopupPlacement;
pub(crate) use chat_composer::ComposerRenderOptions;
pub(crate) use chat_composer::TranscriptFooter;
pub(crate) use chat_composer::composer_layout::FooterLayout;
pub(crate) use composer_gap::ComposerGap;
pub(crate) use footer::footer_hint_items_line;
pub(crate) use footer::inset_footer_hint_area;
pub(crate) use status_line::StatusLine;
pub(crate) use status_line::StatusLineFocus;
use std::collections::VecDeque;
use std::path::PathBuf;

use crate::activation_key_guard::ActivationKeyGuard;
use crate::activation_key_guard::ActivationKeySuppression;
use crate::app::app_server_requests::ResolvedAppServerRequest;
use crate::app_event::AppEvent;
use crate::app_event::ConnectorsSnapshot;
use crate::app_event::HistoryLookupResponse;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::pending_input_preview::PendingInputPreview;
use crate::bottom_pane::pending_thread_approvals::PendingThreadApprovals;
use crate::bottom_pane::unified_exec_footer::UnifiedExecFooter;
use crate::key_hint;
use crate::key_hint::KeyBinding;
use crate::key_hint::KeyBindingListExt;
use crate::keymap::KeymapContext;
use crate::keymap::KeymapContextSet;
use crate::keymap::RuntimeKeymap;
use crate::render::renderable::FlexRenderable;
use crate::render::renderable::Renderable;
use crate::render::renderable::RenderableItem;
use crate::terminal_palette::effective_stdout_color_level;
use crate::terminal_program_status::ProgramStatusKind;
use crate::tui::FrameRequester;
pub(crate) use bottom_pane_view::BottomPaneView;
pub(crate) use bottom_pane_view::ViewCompletion;
pub(crate) use bottom_pane_view::ViewPresentation;
use codex_app_server_protocol::SkillMetadata;
use codex_app_server_protocol::ToolRequestUserInputParams;
use codex_features::Features;
use codex_file_search::FileMatch;
use codex_plugin::PluginCapabilitySummary;
use codex_protocol::ThreadId;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::user_input::TextElement;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use std::time::Duration;
use std::time::Instant;

mod action_required_title;
mod actionable_banner;
mod app_link_view;
mod apply_patch_header;
mod approval_overlay;
mod async_questions;
mod config_panel;
mod empty_state_policy;
mod hook_status;
mod mcp_server_elicitation;
mod multi_select_picker;
pub(crate) use multi_select_picker::MultiSelectItem;
pub(crate) use multi_select_picker::MultiSelectPicker;
mod questions;
mod request_user_input;
mod status_line;
mod status_line_setup;
mod status_line_style;
mod status_surface_preview;
mod title_setup;
pub(crate) mod user_verification;
mod voice_strip;
mod warnings;
mod warnings_view;
pub(crate) use action_required_title::ACTION_REQUIRED_PREVIEW_PREFIX;
pub(crate) use action_required_title::build_action_required_title_text;
pub(crate) use actionable_banner::ActionableBanner;
pub(crate) use actionable_banner::BannerDismissal;
pub(crate) use app_link_view::AppLinkElicitationTarget;
pub(crate) use app_link_view::AppLinkSuggestionType;
pub(crate) use app_link_view::AppLinkView;
pub(crate) use app_link_view::AppLinkViewParams;
pub(crate) use approval_overlay::ApplyPatchApprovalRequest;
pub(crate) use approval_overlay::ApprovalOverlay;
pub(crate) use approval_overlay::ApprovalRequest;
pub(crate) use approval_overlay::ExecApprovalRequest;
pub(crate) use approval_overlay::McpElicitationApprovalRequest;
pub(crate) use approval_overlay::PermissionsApprovalRequest;
pub(crate) use approval_overlay::format_requested_permissions_rule;
pub(crate) use async_questions::AsyncQuestions;
pub(crate) use async_questions::QuestionState;
pub(crate) use async_questions::QuestionSubmission;
pub(crate) use mcp_server_elicitation::McpServerElicitationFormRequest;
pub(crate) use mcp_server_elicitation::McpServerElicitationOverlay;
pub(crate) use request_user_input::RequestUserInputOverlay;
pub(crate) use status_line_style::StatusLineAccent;
pub(crate) use status_line_style::status_line_from_segments;
pub(crate) use voice_strip::VoiceStripPhase;
pub(crate) use voice_strip::VoiceStripState;
mod bottom_pane_view;
mod composer_gap;
mod effort_ignition;
mod view_stack;
pub(crate) use view_stack::CenteredView;
pub(crate) use view_stack::DialogOverlay;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalImageAttachment {
    pub(crate) placeholder: String,
    pub(crate) path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MentionBinding {
    /// Visible mention sigil (`$` or `@`).
    pub(crate) sigil: char,
    /// Mention token text without the leading sigil (`$` or `@`).
    pub(crate) mention: String,
    /// Canonical mention target (for example `app://...` or absolute SKILL.md path).
    pub(crate) path: String,
}
mod chat_composer;
mod chat_composer_history;
mod command_popup;
pub(crate) mod custom_prompt_view;
mod effort_status_line;
mod experimental_features_view;
mod file_search_popup;
mod footer;
mod list_selection_view;
mod memories_settings_view;
mod mention_usage;
pub(crate) use mention_usage::MentionUsage;
mod mentions_v2;
mod picker_presets;
mod picker_rows;
mod picker_style;
mod shortcut_hud;
mod shortcut_overlay;
pub(crate) use picker_style::active_tab_style;
pub(crate) use picker_style::selection_style;
pub(crate) use shortcut_hud::ShortcutHud;
pub(crate) mod prompt_args;
mod selection_picker_layout;
mod skill_popup;
mod skills_toggle_view;
pub(crate) mod slash_commands;
pub(crate) use footer::CollaborationModeIndicator;
pub(crate) use footer::GoalStatusIndicator;
#[cfg(test)]
pub(crate) use footer::goal_status_indicator_line;
pub(crate) use list_selection_view::ColumnWidthMode;
pub(crate) use list_selection_view::ListSelectionView;
pub(crate) use list_selection_view::OnSelectionChangedCallback;
pub(crate) use list_selection_view::PickerSurface;
pub(crate) use list_selection_view::SearchMode;
pub(crate) use list_selection_view::SelectionDescriptionLayout;
pub(crate) use list_selection_view::SelectionRowDisplay;
pub(crate) use list_selection_view::SelectionToggle;
pub(crate) use list_selection_view::SelectionToggleState;
pub(crate) use list_selection_view::SelectionViewParams;
pub(crate) use list_selection_view::SideContentWidth;
pub(crate) use list_selection_view::popup_content_width;
pub(crate) use list_selection_view::side_by_side_layout_widths;
pub(crate) use memories_settings_view::MemoriesSettingsView;
use slash_commands::ServiceTierCommand;
mod feedback_note_view;
mod feedback_view;
mod hooks_browser_view;
pub(crate) use feedback_view::FeedbackAudience;
pub(crate) use feedback_view::feedback_classification;
pub(crate) use feedback_view::feedback_consent_params;
pub(crate) use feedback_view::feedback_selection_params;
pub(crate) use feedback_view::feedback_success_cell;
pub(crate) use skills_toggle_view::SkillsToggleItem;
pub(crate) use skills_toggle_view::SkillsToggleView;
pub(crate) use status_line_setup::StatusLineItem;
pub(crate) use status_line_setup::StatusLineSetupView;
pub(crate) use status_line_setup::StatuslineProviderActions;
pub(crate) use status_surface_preview::StatusSurfacePreviewData;
pub(crate) use status_surface_preview::StatusSurfacePreviewItem;
pub(crate) use title_setup::TerminalTitleItem;
#[cfg(test)]
pub(crate) use title_setup::preview_line_for_title_items;
pub(crate) use title_setup::terminal_title_setup;
mod paste_burst;
mod pending_input_preview;
mod pending_thread_approvals;
mod picker_option;
pub(crate) use picker_option::picker_option_list;
pub(crate) use picker_option::picker_option_row;
pub(crate) mod popup_consts;
mod scroll_state;
mod selection_popup_common;
pub(crate) use selection_popup_common::menu_surface_padding_height;
pub(crate) use selection_popup_common::render_menu_surface;
mod selection_row_layout;
mod selection_tabs;
pub(crate) use selection_tabs::render_filled_tab_bar;
mod startup;
mod textarea;
pub(crate) use textarea::TextArea;
pub(crate) use textarea::TextAreaState;
mod unified_exec_footer;
pub(crate) use feedback_note_view::FeedbackNoteView;
pub(crate) use hooks_browser_view::HooksBrowserView;
pub(crate) use selection_tabs::SelectionTab;

/// How long the "press again to quit" hint stays visible.
///
/// This is shared between:
/// - `ChatWidget`: arming the double-press quit shortcut.
/// - `BottomPane`/`ChatComposer`: rendering and expiring the footer hint.
///
/// Keeping a single value ensures Ctrl+C and Ctrl+D behave identically.
pub(crate) const QUIT_SHORTCUT_TIMEOUT: Duration = Duration::from_secs(1);

const PROMPT_TYPING_IDLE_DELAY: Duration = Duration::from_secs(1);

/// Whether Ctrl+C/Ctrl+D require a second press to quit.
///
/// This UX experiment was enabled by default, but requiring a double press to quit feels janky in
/// practice (especially for users accustomed to shells and other TUIs). Disable it for now while we
/// rethink a better quit/interrupt design.
pub(crate) const DOUBLE_PRESS_QUIT_SHORTCUT_ENABLED: bool = false;

/// The result of offering a cancellation key to a bottom-pane surface.
///
/// This is primarily used for Ctrl+C routing: active views can consume the key to dismiss
/// themselves, and the caller can decide what higher-level action (if any) to take when the key is
/// not handled locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancellationEvent {
    Handled,
    NotHandled,
}

pub(crate) use chat_composer::ChatComposer;
pub(crate) use chat_composer::ChatComposerConfig;
pub(crate) use chat_composer::ClipboardPasteTarget;
pub(crate) use chat_composer::ComposerDraftSnapshot;
pub(crate) use chat_composer::DisconnectedCommandState;
pub(crate) use chat_composer::InputResult;
pub(crate) use chat_composer::KillBufferSnapshot;
pub(crate) use chat_composer::QueuedInputAction;
pub(crate) use chat_composer::RestrictedInputMode;
pub(crate) use chat_composer::ShellPrefixHandling;
pub(crate) use chat_composer_history::HistoryEntry;

use crate::status_indicator_widget::StatusDetailsCapitalization;
use crate::status_indicator_widget::StatusHeader;
use crate::status_indicator_widget::StatusIndicatorWidget;
#[cfg(test)]
pub(crate) use experimental_features_view::ExperimentalFeatureItem;
pub(crate) use experimental_features_view::ExperimentalFeaturesView;
pub(crate) use list_selection_view::SELECTION_TOGGLE_BLOCKED_PREFIX;
pub(crate) use list_selection_view::SELECTION_TOGGLE_UNAVAILABLE_PREFIX;
pub(crate) use list_selection_view::SelectionAction;
pub(crate) use list_selection_view::SelectionItem;
pub(crate) use list_selection_view::SelectionKeyAction;
pub(crate) use list_selection_view::SelectionSecondaryAction;

struct DelayedApprovalRequest {
    request: ApprovalRequest,
    features: Features,
}

/// Pane displayed in the lower half of the chat UI.
///
/// This is the owning container for the prompt input (`ChatComposer`) and the view stack
/// (`BottomPaneView`). It performs local input routing and renders time-based hints, while leaving
/// process-level decisions (quit, interrupt, shutdown) to `ChatWidget`.
pub(crate) struct BottomPane {
    /// Composer is retained even when a BottomPaneView is displayed so the
    /// input state is retained when the view is closed.
    composer: ChatComposer,

    /// Stack of views displayed instead of the composer (e.g. popups/modals).
    view_stack: Vec<Box<dyn BottomPaneView>>,
    pub(crate) key_chord_reset_requested: bool,
    pub(crate) key_chord_pending: bool,
    warnings_view: Option<warnings_view::WarningsView>,
    /// A keep press can close the viewer; its remaining repeats must not edit the draft.
    pub(crate) suppress_warning_keep_repeat: bool,
    pub(crate) view_transition_key_guard: Option<crate::activation_key_guard::ActivationKeyGuard>,
    pub(crate) questions: Option<Box<AsyncQuestions>>,
    delayed_approval_requests: VecDeque<DelayedApprovalRequest>,
    delayed_user_input: Option<Box<RequestUserInputOverlay>>,
    last_composer_activity_at: Option<Instant>,

    app_event_tx: AppEventSender,
    frame_requester: FrameRequester,
    thread_id: Option<ThreadId>,

    has_input_focus: bool,
    enhanced_keys_supported: bool,
    disable_paste_burst: bool,
    is_task_running: bool,
    esc_backtrack_hint: bool,
    animations_enabled: bool,
    effects: codex_config::types::TuiEffects,

    /// Inline status indicator shown above the composer while a task is running.
    status: Option<StatusIndicatorWidget>,
    /// Running-hook summary supplied by the lifecycle owner after its reveal delay.
    hook_status_message: Option<String>,
    inline_banner: Option<actionable_banner::InlineBanner>,
    /// Streaming may drop the row without losing its elapsed time or modal pause.
    status_timer: crate::status_indicator_widget::StatusTimer,
    /// Unified exec session summary source.
    ///
    /// When a status row exists, this summary is mirrored inline in that row;
    /// when no status row exists, it renders as its own footer row.
    unified_exec_footer: UnifiedExecFooter,
    /// Preview of pending steers and queued drafts shown above the composer.
    pending_input_preview: PendingInputPreview,
    /// Inactive threads with pending approval requests.
    pending_thread_approvals: PendingThreadApprovals,
    context_window_percent: Option<i64>,
    context_window_used_tokens: Option<i64>,
    keymap: RuntimeKeymap,
}

pub(crate) struct BottomPaneParams {
    pub(crate) app_event_tx: AppEventSender,
    pub(crate) frame_requester: FrameRequester,
    pub(crate) has_input_focus: bool,
    pub(crate) enhanced_keys_supported: bool,
    pub(crate) placeholder_text: String,
    pub(crate) disable_paste_burst: bool,
    pub(crate) animations_enabled: bool,
    pub(crate) effects: codex_config::types::TuiEffects,
    pub(crate) skills: Option<Vec<SkillMetadata>>,
}

impl BottomPane {
    pub(crate) fn set_mention_usage_home(
        &mut self,
        codex_home: &std::path::Path,
        persistence: codex_config::types::HistoryPersistence,
    ) {
        self.composer.mention_usage = MentionUsage::load(codex_home, persistence);
    }

    pub(crate) fn mention_usage_mut(&mut self) -> &mut MentionUsage {
        &mut self.composer.mention_usage
    }

    pub fn new(params: BottomPaneParams) -> Self {
        Self::new_with_composer_config(params, ChatComposerConfig::default())
    }

    /// Construct a bottom pane with explicitly restricted composer behavior.
    pub(crate) fn new_with_composer_config(
        params: BottomPaneParams,
        composer_config: ChatComposerConfig,
    ) -> Self {
        let BottomPaneParams {
            app_event_tx,
            frame_requester,
            has_input_focus,
            enhanced_keys_supported,
            placeholder_text,
            disable_paste_burst,
            animations_enabled,
            effects,
            skills,
        } = params;
        let mut composer = ChatComposer::new_with_config(
            has_input_focus,
            app_event_tx.clone(),
            enhanced_keys_supported,
            placeholder_text,
            disable_paste_burst,
            composer_config,
        );
        composer.set_frame_requester(frame_requester.clone());
        let keymap = RuntimeKeymap::defaults();
        composer.set_keymap_bindings(&keymap);
        composer.set_skill_mentions(skills);
        Self {
            composer,
            view_stack: Vec::new(),
            key_chord_reset_requested: false,
            key_chord_pending: false,
            warnings_view: None,
            suppress_warning_keep_repeat: false,
            view_transition_key_guard: None,
            questions: None,
            delayed_approval_requests: VecDeque::new(),
            delayed_user_input: None,
            last_composer_activity_at: None,
            app_event_tx,
            frame_requester,
            thread_id: None,
            has_input_focus,
            enhanced_keys_supported,
            disable_paste_burst,
            is_task_running: false,
            status: None,
            hook_status_message: None,
            inline_banner: None,
            status_timer: crate::status_indicator_widget::StatusTimer::default(),
            unified_exec_footer: UnifiedExecFooter::new(),
            pending_input_preview: PendingInputPreview::new(),
            pending_thread_approvals: PendingThreadApprovals::new(),
            esc_backtrack_hint: false,
            animations_enabled,
            effects,
            context_window_percent: None,
            context_window_used_tokens: None,
            keymap,
        }
    }

    pub fn set_skills(&mut self, skills: Option<Vec<SkillMetadata>>) {
        self.composer.set_skill_mentions(skills);
        self.request_redraw();
    }

    /// Update image-paste behavior for the active composer and repaint immediately.
    ///
    /// Callers use this to keep composer affordances aligned with model capabilities.
    pub fn set_image_paste_enabled(&mut self, enabled: bool) {
        self.composer.set_image_paste_enabled(enabled);
        self.request_redraw();
    }

    pub(crate) fn set_motion_preferences(&mut self, tui: &codex_config::types::Tui) {
        self.animations_enabled = tui.animations;
        self.effects = tui.effects;
        if let Some(status) = self.status.as_mut() {
            status.set_motion_preferences(tui);
        }
        self.request_redraw();
    }

    /// Mirrors the effective reasoning effort into the composer so its next
    /// visible frame can play a one-shot Max/Ultra effect.
    pub(crate) fn set_active_reasoning_effort(&mut self, effort: Option<&ReasoningEffort>) {
        let animations_enabled = effort_ignition::effort_animation_enabled(
            self.animations_enabled && self.effects.effort,
            effective_stdout_color_level(),
        );
        if self
            .composer
            .set_active_reasoning_effort(effort, animations_enabled)
        {
            self.request_redraw();
        }
    }

    /// Establishes a restored thread's effort without replaying its one-shot animation.
    pub(crate) fn set_active_reasoning_effort_baseline(
        &mut self,
        effort: Option<&ReasoningEffort>,
    ) {
        self.composer.set_active_reasoning_effort_baseline(effort);
    }

    pub fn set_connectors_snapshot(&mut self, snapshot: Option<ConnectorsSnapshot>) {
        self.composer.set_connector_mentions(snapshot);
        self.request_redraw();
    }

    pub fn set_plugin_mentions(&mut self, plugins: Option<Vec<PluginCapabilitySummary>>) {
        self.composer.set_plugin_mentions(plugins);
        self.request_redraw();
    }

    pub(crate) fn enable_agents_navigation(&mut self) {
        self.composer.command_center_enabled = true;
    }

    pub(crate) fn agents_navigation_key_available(&self) -> bool {
        let left = KeyEvent::from(KeyCode::Left);
        self.composer.agents_navigation_key_available()
            && !crate::keymap::keymap_action_ids()
                .filter(|action| {
                    matches!(
                        action.context,
                        KeymapContext::Global | KeymapContext::Chat | KeymapContext::Voice
                    )
                })
                .any(|action| {
                    crate::keymap::bindings_for_action(
                        &self.keymap,
                        action.context.config_name(),
                        action.action,
                    )
                    .is_some_and(|bindings| bindings.is_pressed(left))
                })
            && !self.keymap.chords.bindings.iter().any(|binding| {
                matches!(
                    binding.action.context,
                    KeymapContext::Global | KeymapContext::Chat | KeymapContext::Voice
                ) && binding.chord.prefix.is_press(left)
            })
    }

    pub(crate) fn set_task_mentions_enabled(&mut self, enabled: bool) {
        self.composer.set_task_mentions_enabled(enabled);
        self.request_redraw();
    }

    pub(crate) fn task_mentions_enabled(&self) -> bool {
        self.composer.task_mentions_enabled()
    }

    pub(crate) fn on_task_search_result(
        &mut self,
        query: &str,
        matches: Vec<crate::task_mentions::TaskMention>,
    ) {
        self.composer.on_task_search_result(query, matches);
        self.request_redraw();
    }

    pub fn set_plugins_command_enabled(&mut self, enabled: bool) {
        self.composer.set_plugins_command_enabled(enabled);
        self.request_redraw();
    }

    pub fn set_token_activity_command_enabled(&mut self, enabled: bool) {
        self.composer.set_token_activity_command_enabled(enabled);
        self.request_redraw();
    }

    pub fn set_mentions_v2_enabled(&mut self, enabled: bool) {
        self.composer.set_mentions_v2_enabled(enabled);
        self.request_redraw();
    }

    pub fn take_mention_bindings(&mut self) -> Vec<MentionBinding> {
        self.composer.take_mention_bindings()
    }

    pub fn take_recent_submission_mention_bindings(&mut self) -> Vec<MentionBinding> {
        self.composer.take_recent_submission_mention_bindings()
    }

    /// Add a staged slash-command draft to the composer's local recall list.
    ///
    /// This should be called exactly once after `ChatWidget` dispatches a recognized command.
    /// Slash recall records the submitted command text regardless of whether the command succeeds.
    pub(crate) fn record_pending_slash_command_history(&mut self) {
        self.composer.record_pending_slash_command_history();
    }

    pub(super) fn keymap(&self) -> &RuntimeKeymap {
        &self.keymap
    }

    /// Replace all bottom-pane keymap caches from one resolved runtime keymap.
    ///
    /// The bottom pane owns several input surfaces: composer, overlays, and
    /// selection views. Applying one snapshot through this method keeps those
    /// surfaces synchronized after config reloads or interactive remaps. Callers
    /// should not update the composer directly unless they deliberately want
    /// overlays and selection views to continue using the previous bindings.
    pub fn set_keymap_bindings(&mut self, keymap: &RuntimeKeymap) {
        self.keymap = keymap.clone();
        if let Some(view) = &mut self.warnings_view {
            view.set_keymap(keymap);
        }
        self.composer.set_keymap_bindings(keymap);
        if let Some(questions) = &mut self.questions {
            questions.set_keymap(keymap);
        }
        // Show the first shortcut from the same keymap ChatWidget uses to handle queued edits.
        self.pending_input_preview
            .set_edit_binding(keymap.primary_hint(KeymapContext::Chat, "edit_queued_message"));
        let interrupt_binding = keymap.primary_hint(KeymapContext::Chat, "interrupt_turn");
        self.pending_input_preview
            .set_interrupt_binding(interrupt_binding);
        if let Some(status) = self.status.as_mut() {
            status.set_interrupt_binding(interrupt_binding);
        }
        self.request_redraw();
    }

    pub(crate) fn transcript_shortcut_hint(&self) -> Option<crate::key_hint::ShortcutHint> {
        self.keymap
            .primary_hint(KeymapContext::Global, "open_transcript")
    }

    /// Clear pending attachments and mention bindings e.g. when a slash command doesn't submit text.
    pub(crate) fn drain_pending_submission_state(&mut self) {
        let _ = self.take_recent_submission_images_with_placeholders();
        let _ = self.take_remote_image_urls();
        let _ = self.take_recent_submission_mention_bindings();
        let _ = self.take_mention_bindings();
    }

    pub fn set_collaboration_modes_enabled(&mut self, enabled: bool) {
        self.composer.set_collaboration_modes_enabled(enabled);
        self.request_redraw();
    }

    pub fn set_connectors_enabled(&mut self, enabled: bool) {
        self.composer.set_connectors_enabled(enabled);
    }

    #[cfg(target_os = "windows")]
    pub fn set_windows_degraded_sandbox_active(&mut self, enabled: bool) {
        self.composer.set_windows_degraded_sandbox_active(enabled);
        self.request_redraw();
    }

    pub fn set_collaboration_mode_indicator(
        &mut self,
        indicator: Option<CollaborationModeIndicator>,
    ) {
        self.composer.set_collaboration_mode_indicator(indicator);
        self.request_redraw();
    }

    pub fn set_goal_status_indicator(&mut self, indicator: Option<GoalStatusIndicator>) {
        self.composer.set_goal_status_indicator(indicator);
        self.request_redraw();
    }

    pub fn set_ide_context_active(&mut self, active: bool) {
        self.composer.set_ide_context_active(active);
        self.request_redraw();
    }

    pub fn set_worktrees_enabled(&mut self, enabled: bool) {
        self.composer.set_worktrees_enabled(enabled);
        self.request_redraw();
    }

    pub fn set_service_tier_commands_enabled(&mut self, enabled: bool) {
        self.composer.set_service_tier_commands_enabled(enabled);
        self.request_redraw();
    }

    pub fn set_daybreak_command_description(&mut self, description: Option<&'static str>) {
        self.composer.set_daybreak_command_description(description);
        self.request_redraw();
    }

    pub fn set_service_tier_commands(&mut self, commands: Vec<ServiceTierCommand>) {
        self.composer.set_service_tier_commands(commands);
        self.request_redraw();
    }

    pub fn set_goal_command_enabled(&mut self, enabled: bool) {
        self.composer.set_goal_command_enabled(enabled);
        self.request_redraw();
    }

    pub fn set_voice_command_enabled(&mut self, enabled: bool) {
        self.composer.set_voice_command_enabled(enabled);
        self.request_redraw();
    }

    pub(crate) fn set_side_conversation_active(&mut self, active: bool) {
        self.composer.set_side_conversation_active(active);
        self.request_redraw();
    }

    pub(crate) fn set_placeholder_text(&mut self, placeholder: String) {
        self.composer.set_placeholder_text(placeholder);
        self.request_redraw();
    }

    pub(crate) fn set_parent_owned_thread(&mut self) {
        self.composer.set_parent_owned_thread();
        self.request_redraw();
    }

    pub(crate) fn set_vim_enabled(&mut self, enabled: bool) {
        self.composer.set_vim_enabled(enabled);
        if let Some(questions) = &mut self.questions {
            questions.set_vim_enabled(enabled);
        }
        self.request_redraw();
    }

    pub(crate) fn take_kill_buffer_snapshot(&mut self) -> KillBufferSnapshot {
        self.composer.take_kill_buffer_snapshot()
    }

    pub(crate) fn restore_kill_buffer_snapshot(&mut self, snapshot: KillBufferSnapshot) {
        self.composer.restore_kill_buffer_snapshot(snapshot);
    }

    pub(crate) fn toggle_vim_enabled(&mut self) -> bool {
        let enabled = self.composer.toggle_vim_enabled();
        if let Some(questions) = &mut self.questions {
            questions.set_vim_enabled(enabled);
        }
        self.request_redraw();
        enabled
    }

    pub fn status_widget(&self) -> Option<&StatusIndicatorWidget> {
        self.status.as_ref()
    }

    pub(crate) fn status_widget_mut(&mut self) -> Option<&mut StatusIndicatorWidget> {
        self.status.as_mut()
    }

    pub(crate) fn status_elapsed(&self) -> Option<Duration> {
        self.is_task_running
            .then(|| self.status_timer.elapsed_at(Instant::now()))
    }

    pub(crate) fn reset_status_timer(&mut self, elapsed: Duration) {
        self.status_timer.reset(elapsed);
    }

    pub(crate) fn set_status_timer_origin(&mut self, started_at: Option<Instant>) {
        self.status_timer.display_started_at = started_at;
        self.request_redraw();
    }

    pub fn skills(&self) -> Option<&Vec<SkillMetadata>> {
        self.composer.skills()
    }

    pub fn plugins(&self) -> Option<&Vec<PluginCapabilitySummary>> {
        self.composer.plugins()
    }

    #[cfg(test)]
    pub(crate) fn context_window_percent(&self) -> Option<i64> {
        self.context_window_percent
    }

    #[cfg(test)]
    pub(crate) fn context_window_used_tokens(&self) -> Option<i64> {
        self.context_window_used_tokens
    }

    fn active_view(&self) -> Option<&dyn BottomPaneView> {
        self.view_stack.last().map(std::convert::AsRef::as_ref)
    }

    pub(crate) fn current_patch_approval(&self) -> Option<&ApplyPatchApprovalRequest> {
        self.view_stack
            .iter()
            .rev()
            .find_map(|view| view.current_patch_approval())
    }

    fn push_view(&mut self, view: Box<dyn BottomPaneView>) {
        self.key_chord_reset_requested = true;
        self.view_stack.push(view);
        self.schedule_active_view_frame();
        self.request_redraw();
    }

    fn pop_active_view_with_completion(&mut self, completion: Option<ViewCompletion>) {
        if self.view_stack.pop().is_some() {
            match completion {
                Some(ViewCompletion::Accepted) => {
                    while self
                        .view_stack
                        .last()
                        .is_some_and(|view| view.dismiss_after_child_accept())
                    {
                        self.view_stack.pop();
                    }
                }
                Some(ViewCompletion::Cancelled) => {
                    if let Some(view) = self.view_stack.last_mut() {
                        view.clear_dismiss_after_child_accept();
                    }
                }
                None => {}
            }
            self.on_view_stack_depth_decreased();
        }
    }

    fn on_view_stack_depth_decreased(&mut self) {
        self.key_chord_reset_requested = true;
        if self.view_stack.is_empty() {
            self.on_active_view_complete();
        }
    }

    fn prompt_delay_remaining(&self, now: Instant) -> Option<Duration> {
        self.last_composer_activity_at.and_then(|last_activity_at| {
            last_activity_at
                .checked_add(PROMPT_TYPING_IDLE_DELAY)
                .and_then(|show_at| show_at.checked_duration_since(now))
                .filter(|delay| !delay.is_zero())
        })
    }

    pub(crate) fn record_composer_activity_at(&mut self, now: Instant) {
        self.last_composer_activity_at = Some(now);
        if self.has_delayed_prompt()
            && let Some(delay) = self.prompt_delay_remaining(now)
        {
            self.request_redraw_in(delay);
        }
    }

    pub(crate) fn clear_delayed_prompts(&mut self) {
        self.delayed_approval_requests.clear();
        self.delayed_user_input = None;
    }

    fn tick_delayed_question_at(&mut self, now: Instant) {
        // Keep the original timeout running even if typing never pauses.
        if let Some(question) = &mut self.delayed_user_input {
            question.pre_draw_tick(now);
            if question.is_complete() {
                self.delayed_user_input = None;
            }
        }
    }

    fn maybe_show_delayed_prompts_at(&mut self, now: Instant) {
        self.tick_delayed_question_at(now);
        // A leader can stay pending beyond the idle deadline. Its next stroke
        // still belongs to the shortcut until it completes or is cancelled.
        if self.key_chord_pending
            && let Some(question) = &self.delayed_user_input
        {
            if let Some(delay) = question.next_frame_delay() {
                self.request_redraw_in(delay);
            }
            return;
        }
        // Questions can cover a picker after typing pauses.
        // Approvals wait until the user leaves the active view.
        if !self.has_delayed_prompt()
            || (!self.view_stack.is_empty() && self.delayed_user_input.is_none())
        {
            return;
        }
        if let Some(delay) = self.prompt_delay_remaining(now) {
            self.request_redraw_in(delay);
            return;
        }

        // Keep questions ahead of delayed approvals when both are waiting.
        if let Some(request) = self.delayed_user_input.take() {
            self.show_user_input_request(request);
            return;
        }

        // Promote the oldest delayed approval once typing has been idle long enough.
        // `ApprovalOverlay` advances its internal queue with `pop()`, so drain the
        // remaining delayed approvals from the back to preserve FIFO display order.
        let Some(first) = self.delayed_approval_requests.pop_front() else {
            return;
        };
        let mut modal = ApprovalOverlay::new(
            first.request,
            self.app_event_tx.clone(),
            first.features,
            self.keymap.approval.clone(),
            self.keymap.list.clone(),
        );
        while let Some(delayed) = self.delayed_approval_requests.pop_back() {
            modal.enqueue_request(delayed.request);
        }
        self.pause_status_timer_for_modal();
        self.push_view(Box::new(modal));
    }

    /// Preserve restricted drafts, allowing recovery commands only for connected unavailable threads.
    pub(crate) fn handle_restricted_key(
        &mut self,
        key: KeyEvent,
        mode: RestrictedInputMode,
    ) -> InputResult {
        if mode == RestrictedInputMode::DraftHandoff {
            let result = self.composer.handle_restricted_key(key, mode);
            if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                self.record_composer_activity_at(Instant::now());
            }
            self.request_redraw();
            return result;
        }
        self.view_stack.clear();
        self.warnings_view = None;
        self.clear_delayed_prompts();
        self.composer
            .set_input_enabled(/*enabled*/ true, /*placeholder*/ None);
        let result = self.composer.handle_restricted_key(key, mode);
        self.request_redraw();
        result
    }

    /// Forward a key event to the active view or the composer.
    pub fn handle_key_event(&mut self, key_event: KeyEvent) -> InputResult {
        self.handle_key_event_with_activation_key(key_event, /*activation_key*/ None)
    }

    pub(crate) fn handle_key_event_with_activation_key(
        &mut self,
        key_event: KeyEvent,
        activation_key: Option<KeyBinding>,
    ) -> InputResult {
        let routed_key = activation_key.unwrap_or_else(|| KeyBinding::from_event(key_event));
        if self.consume_view_transition_key(routed_key, key_event.kind) {
            return InputResult::None;
        }
        if key_event.kind == KeyEventKind::Release {
            // A modal may cover the config panel while its child editor is queued.
            // Let the panel see the release so the next fresh press is not swallowed.
            for view in &mut self.view_stack {
                view.handle_key_release(key_event);
            }
        } else if matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && self.view_stack.len() > 1
        {
            let covered_view_count = self.view_stack.len() - 1;
            for view in &mut self.view_stack[..covered_view_count] {
                view.observe_key_event_while_covered(key_event, routed_key);
            }
        }
        // Edits and cursor movements can be bound to arbitrary keys.
        if matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && (self.warnings_active()
                || self.delayed_user_input.is_some()
                || self.view_stack.last().is_none_or(|view| {
                    view.search_query().is_some()
                        || view.keymap_contexts().contains(KeymapContext::Editor)
                }))
        {
            self.record_composer_activity_at(Instant::now());
        }
        if self.warnings_active() {
            if self
                .warnings_view
                .as_mut()
                .is_some_and(|view| view.handle_key(key_event))
                && let Some(view) = self.warnings_view.take()
            {
                self.suppress_warning_keep_repeat =
                    key_hint::plain(KeyCode::Char('k')).is_press(key_event);
                view.close();
            }
            self.request_redraw();
            return InputResult::None;
        }
        if self.view_stack.is_empty()
            && let Some(questions) = self.questions.as_mut().filter(|q| q.expanded)
        {
            questions
                .composer
                .copy_history_for_key(&self.composer, key_event);
            questions.composer.set_task_running(self.is_task_running);
            questions.handle_key_event(key_event);
            self.request_redraw();
            self.schedule_active_view_frame();
            return InputResult::None;
        }
        // If a modal/view is active, handle it here; otherwise forward to composer.
        if !self.view_stack.is_empty() {
            if key_event.kind == KeyEventKind::Release {
                return InputResult::None;
            }

            // We need three pieces of information after routing the key:
            // whether Esc completed the view, whether the view finished for any
            // reason, and whether a paste-burst timer should be scheduled.
            let (ctrl_c_completed, view_complete, completion, view_in_paste_burst) = {
                let last_index = self.view_stack.len() - 1;
                let view = &mut self.view_stack[last_index];
                let prefer_esc =
                    key_event.code == KeyCode::Esc && view.prefer_esc_to_handle_key_event();
                let cancel_handled = key_event.code == KeyCode::Esc
                    && !prefer_esc
                    && matches!(view.on_ctrl_c(), CancellationEvent::Handled);
                if !cancel_handled {
                    view.handle_key_event_with_activation_key(key_event, activation_key);
                }
                let complete = view.is_complete();
                (
                    cancel_handled && complete,
                    complete,
                    view.completion(),
                    view.is_in_paste_burst(),
                )
            };

            if ctrl_c_completed {
                self.pop_active_view_with_completion(completion);
                if let Some(next_view) = self.view_stack.last()
                    && next_view.is_in_paste_burst()
                {
                    self.request_redraw_in(ChatComposer::recommended_paste_flush_delay());
                }
            } else if view_complete {
                self.pop_active_view_with_completion(completion);
            } else if view_in_paste_burst {
                self.request_redraw_in(ChatComposer::recommended_paste_flush_delay());
            }
            self.request_redraw();
            InputResult::None
        } else {
            if self.handle_inline_banner_key(key_event) {
                return InputResult::None;
            }
            // Allow the configured interrupt while a task is running, even when its
            // status row is hidden or the composer has focus.
            // When a popup is active, prefer dismissing it over interrupting the task.
            if self.should_interrupt_running_task(key_event) {
                if let Some(status) = &self.status {
                    status.interrupt();
                } else {
                    self.app_event_tx.interrupt();
                }
                self.request_redraw();
                return InputResult::None;
            }
            let (input_result, needs_redraw) = self.composer.handle_key_event(key_event);
            if needs_redraw {
                self.request_redraw();
            }
            if self.composer.is_in_paste_burst() {
                self.request_redraw_in(ChatComposer::recommended_paste_flush_delay());
            }
            input_result
        }
    }

    /// Return the contexts whose ordinary handlers can consume the next key.
    pub(crate) fn keymap_contexts(&self) -> KeymapContextSet {
        if self.warnings_active()
            && let Some(view) = &self.warnings_view
        {
            return view.keymap_contexts();
        }
        if let Some(view) = self.view_stack.last() {
            view.keymap_contexts()
        } else if let Some(questions) = self.questions.as_ref().filter(|q| q.expanded) {
            questions.keymap_contexts()
        } else {
            self.composer.keymap_contexts()
        }
    }

    /// Handles a Ctrl+C press within the bottom pane.
    ///
    /// An active modal view is given the first chance to consume the key (typically to dismiss
    /// itself). If no view is active, Ctrl+C cancels active history search before falling back to
    /// clearing draft composer input.
    ///
    /// This method may show the quit shortcut hint as a user-visible acknowledgement that Ctrl+C
    /// was received, but it does not decide whether the process should exit; `ChatWidget` owns the
    /// quit/interrupt state machine and uses the result to decide what happens next.
    pub(crate) fn on_ctrl_c(&mut self) -> CancellationEvent {
        if self.warnings_active() {
            if let Some(view) = self.warnings_view.take() {
                view.close();
            }
            self.request_redraw();
            return CancellationEvent::Handled;
        }
        if self.view_stack.is_empty()
            && let Some(questions) = self.questions.as_mut().filter(|q| q.expanded)
        {
            return questions.on_ctrl_c();
        }
        if let Some(view) = self.view_stack.last_mut() {
            let event = view.on_ctrl_c();
            let view_complete = view.is_complete();
            let completion = view.completion();
            if matches!(event, CancellationEvent::Handled) {
                if view_complete {
                    self.pop_active_view_with_completion(completion);
                }
                self.show_quit_shortcut_hint(key_hint::ctrl(KeyCode::Char('c')));
                self.request_redraw();
            }
            event
        } else if self.composer.cancel_vim_search() || self.composer.cancel_history_search() {
            self.request_redraw();
            CancellationEvent::Handled
        } else if self.composer_is_empty() {
            CancellationEvent::NotHandled
        } else {
            self.view_stack.pop();
            self.clear_composer_for_ctrl_c();
            self.show_quit_shortcut_hint(key_hint::ctrl(KeyCode::Char('c')));
            self.request_redraw();
            CancellationEvent::Handled
        }
    }

    pub fn handle_paste(&mut self, pasted: String) {
        self.interrupt_config_editor_transition();
        if !pasted.is_empty() {
            self.record_composer_activity_at(Instant::now());
        }
        if self.warnings_active() {
            self.request_redraw();
            return;
        }
        if self.view_stack.is_empty()
            && let Some(questions) = self.questions.as_mut().filter(|q| q.expanded)
        {
            questions.handle_paste(pasted);
            self.request_redraw();
            return;
        }
        if let Some(view) = self.view_stack.last_mut() {
            let needs_redraw = view.handle_paste(pasted);
            let view_complete = view.is_complete();
            if view_complete {
                self.view_stack.clear();
                self.on_active_view_complete();
            }
            if needs_redraw || view_complete {
                self.request_redraw();
            }
        } else {
            let needs_redraw = self.composer.handle_paste(pasted);
            if needs_redraw {
                self.request_redraw();
            }
        }
    }

    pub(crate) fn insert_str(&mut self, text: &str) {
        self.composer.insert_str(text);
        self.request_redraw();
    }

    pub(crate) fn set_composer_restricted_input_mode(&mut self, mode: Option<RestrictedInputMode>) {
        self.composer.set_restricted_input_mode(mode);
    }

    pub(crate) fn pre_draw_tick(&mut self) {
        self.pre_draw_tick_at(Instant::now());
    }

    fn pre_draw_tick_at(&mut self, now: Instant) {
        self.composer.sync_popups();
        self.maybe_show_delayed_prompts_at(now);
        if let Some(status) = &mut self.status {
            status.prepare_frame(now);
        }
        self.tick_active_view(now);
        self.schedule_active_view_frame();
    }

    fn tick_active_view(&mut self, now: Instant) {
        let Some(view) = self.view_stack.last_mut() else {
            return;
        };
        let needs_redraw = view.pre_draw_tick(now);
        let view_complete = view.is_complete();
        if view_complete {
            let completion = view.completion();
            self.pop_active_view_with_completion(completion);
        }
        if needs_redraw || view_complete {
            self.key_chord_reset_requested = true;
            self.request_redraw();
        }
    }

    fn schedule_active_view_frame(&self) {
        if let Some(questions) = &self.questions {
            if let Some(delay) = questions.next_frame_delay() {
                self.request_redraw_in(delay);
            }
            if questions.is_in_paste_burst() {
                self.request_redraw_in(ChatComposer::recommended_paste_flush_delay());
            }
        }
        if let Some(delay) = self.active_view().map_or_else(
            || self.composer.footer_flash_delay(),
            BottomPaneView::next_frame_delay,
        ) {
            self.request_redraw_in(delay);
        }
    }

    /// Replace the composer text with `text`.
    ///
    /// This is intended for fresh input where mention linkage does not need to
    /// survive; it routes to `ChatComposer::set_text_content`, which resets
    /// mention bindings.
    pub(crate) fn set_composer_text(
        &mut self,
        text: String,
        text_elements: Vec<TextElement>,
        local_image_paths: Vec<PathBuf>,
    ) {
        self.composer
            .set_text_content(text, text_elements, local_image_paths);
        self.composer.move_cursor_to_end();
        self.request_redraw();
    }

    /// Replace the composer text while preserving mention link targets.
    ///
    /// Use this when rehydrating a draft after a local validation/gating
    /// failure (for example unsupported image submit) so previously selected
    /// mention targets remain stable across retry.
    pub(crate) fn set_composer_text_with_mention_bindings(
        &mut self,
        text: String,
        text_elements: Vec<TextElement>,
        local_image_paths: Vec<PathBuf>,
        mention_bindings: Vec<MentionBinding>,
        shell_prefix: ShellPrefixHandling,
    ) {
        self.composer.edit_stored_draft(|composer| {
            composer.set_text_content_with_shell_prefix(
                text,
                text_elements,
                local_image_paths,
                mention_bindings,
                shell_prefix,
            );
            composer.move_cursor_to_end();
        });
        self.request_redraw();
    }

    #[allow(dead_code)]
    pub(crate) fn set_composer_input_enabled(
        &mut self,
        enabled: bool,
        placeholder: Option<String>,
    ) {
        if !enabled {
            self.composer.cancel_vim_search();
            self.composer.cancel_history_search();
        }
        self.composer.set_input_enabled(enabled, placeholder);
        self.request_redraw();
    }

    pub(crate) fn show_shutdown_in_progress(&mut self) {
        self.view_stack.clear();
        self.warnings_view = None;
        self.composer.show_shutdown_in_progress();
        self.request_redraw();
    }

    pub(crate) fn clear_composer_for_ctrl_c(&mut self) {
        if let Some(text) = self.composer.clear_for_ctrl_c() {
            if let Some(thread_id) = self.thread_id {
                self.app_event_tx
                    .send(AppEvent::AppendMessageHistoryEntry { thread_id, text });
            } else {
                tracing::warn!(
                    "failed to append Ctrl+C-cleared draft to history: no active thread id"
                );
            }
        }
        self.request_redraw();
    }

    /// Get the current composer text (for tests and programmatic checks).
    pub(crate) fn composer_text(&self) -> String {
        self.composer.current_text()
    }

    #[cfg(test)]
    pub(crate) fn composer_cursor(&self) -> usize {
        self.composer.current_cursor()
    }

    #[cfg(test)]
    pub(crate) fn composer_text_elements(&self) -> Vec<TextElement> {
        self.composer.text_elements()
    }

    pub(crate) fn composer_local_images(&self) -> &[LocalImageAttachment] {
        self.composer.local_images()
    }

    #[cfg(test)]
    pub(crate) fn composer_local_image_paths(&self) -> Vec<PathBuf> {
        self.composer.local_image_paths()
    }

    pub(crate) fn composer_text_with_pending(&self) -> String {
        self.composer.current_text_with_pending()
    }

    /// Include buffered typing before a shortcut takes ownership of composer input.
    pub(crate) fn flush_pending_composer_input(&mut self) {
        self.composer.flush_pending_input();
    }

    /// Returns whether the composer currently accepts interactive draft edits.
    pub(crate) fn composer_input_enabled(&self) -> bool {
        self.composer.input_enabled()
    }

    pub(crate) fn composer_pending_pastes(&self) -> Vec<(String, String)> {
        self.composer.draft_snapshot().pending_pastes
    }

    pub(crate) fn apply_external_edit(&mut self, text: String) {
        self.composer.apply_external_edit(text);
        self.request_redraw();
    }

    pub(crate) fn set_footer_hint_override(&mut self, items: Option<Vec<(String, String)>>) {
        if let Some(view) = &mut self.warnings_view {
            view.pending_hint = items.clone();
        }
        self.composer.set_footer_hint_override(items);
        self.request_redraw();
    }

    pub(crate) fn set_voice_strip(&mut self, state: Option<VoiceStripState>) {
        self.composer
            .set_voice_strip(state, self.frame_requester.clone());
        self.request_redraw();
    }

    pub(crate) fn set_remote_image_urls(&mut self, urls: Vec<String>) {
        self.composer
            .edit_stored_draft(|composer| composer.set_remote_image_urls(urls));
        self.request_redraw();
    }

    pub(crate) fn remote_image_urls(&self) -> Vec<String> {
        self.composer.remote_image_urls()
    }

    pub(crate) fn take_remote_image_urls(&mut self) -> Vec<String> {
        let urls = self.composer.take_remote_image_urls();
        self.request_redraw();
        urls
    }

    pub(crate) fn set_composer_pending_pastes(&mut self, pending_pastes: Vec<(String, String)>) {
        self.composer
            .edit_stored_draft(|composer| composer.set_pending_pastes(pending_pastes));
        self.request_redraw();
    }

    /// Update the status indicator header (defaults to "Working") and details below it.
    ///
    /// Passing `None` clears any existing details. Returns whether the active status indicator
    /// was updated and requested a redraw.
    pub(crate) fn update_status(
        &mut self,
        header: impl Into<StatusHeader>,
        details: Option<String>,
        details_capitalization: StatusDetailsCapitalization,
        details_max_lines: usize,
    ) -> bool {
        if let Some(status) = self.status.as_mut() {
            status.update_header(header);
            status.update_details(details, details_capitalization, details_max_lines.max(1));
            self.request_redraw();
            return true;
        }
        false
    }

    /// Show the transient "press again to quit" hint for `key`.
    ///
    /// `ChatWidget` owns the quit shortcut state machine (it decides when quit is
    /// allowed), while the bottom pane owns rendering. We also schedule a redraw
    /// after [`QUIT_SHORTCUT_TIMEOUT`] so the hint disappears even if the user
    /// stops typing and no other events trigger a draw.
    pub(crate) fn show_quit_shortcut_hint(&mut self, key: KeyBinding) {
        if !DOUBLE_PRESS_QUIT_SHORTCUT_ENABLED {
            return;
        }

        self.composer
            .show_quit_shortcut_hint(key, self.has_input_focus);
        let frame_requester = self.frame_requester.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tokio::time::sleep(QUIT_SHORTCUT_TIMEOUT).await;
                frame_requester.schedule_frame();
            });
        } else {
            // In tests (and other non-Tokio contexts), fall back to a thread so
            // the hint can still expire without requiring an explicit draw.
            std::thread::spawn(move || {
                std::thread::sleep(QUIT_SHORTCUT_TIMEOUT);
                frame_requester.schedule_frame();
            });
        }
        self.request_redraw();
    }

    /// Clear the "press again to quit" hint immediately.
    pub(crate) fn clear_quit_shortcut_hint(&mut self) {
        self.composer.clear_quit_shortcut_hint(self.has_input_focus);
        self.request_redraw();
    }

    #[cfg(test)]
    pub(crate) fn quit_shortcut_hint_visible(&self) -> bool {
        self.composer.quit_shortcut_hint_visible()
    }

    #[cfg(test)]
    pub(crate) fn status_indicator_visible(&self) -> bool {
        self.status_widget().is_some()
    }

    pub(crate) fn status_line_area(&self) -> ratatui::layout::Rect {
        self.composer.status_line_area()
    }

    pub(crate) fn status_line_content(&self) -> Option<&StatusLine> {
        self.composer.status_line_content()
    }

    pub(crate) fn show_esc_backtrack_hint(&mut self) {
        self.esc_backtrack_hint = true;
        self.composer.set_esc_backtrack_hint(/*show*/ true);
        self.request_redraw();
    }

    pub(crate) fn clear_esc_backtrack_hint(&mut self) {
        if self.esc_backtrack_hint {
            self.esc_backtrack_hint = false;
            self.composer.set_esc_backtrack_hint(/*show*/ false);
            self.request_redraw();
        }
    }

    // esc_backtrack_hint_visible removed; hints are controlled internally.

    pub fn set_task_running(&mut self, running: bool) {
        let was_running = self.is_task_running;
        self.is_task_running = running;
        self.composer.set_task_running(running);

        if running {
            if !was_running {
                self.status_timer.reset(Duration::ZERO);
                if self.status.is_none() {
                    self.status = Some(StatusIndicatorWidget::new(
                        self.app_event_tx.clone(),
                        self.frame_requester.clone(),
                        self.animations_enabled,
                        self.effects,
                    ));
                }
                if let Some(status) = self.status.as_mut() {
                    status.set_interrupt_hint_visible(/*visible*/ true);
                    status.set_interrupt_binding(
                        self.keymap
                            .primary_hint(KeymapContext::Chat, "interrupt_turn"),
                    );
                }
                self.sync_status_inline_message();
                self.request_redraw();
            }
        } else {
            // Hide the status indicator when a task completes, but keep other modal views.
            self.hide_status_indicator();
        }
    }

    pub(crate) fn set_queue_submissions(&mut self, queue_submissions: bool) {
        self.composer.set_queue_submissions(queue_submissions);
    }

    /// Hide the status indicator while leaving task-running state untouched.
    pub(crate) fn hide_status_indicator(&mut self) {
        if self.status.take().is_some() {
            self.request_redraw();
        }
    }

    pub(crate) fn ensure_status_indicator(&mut self) {
        if self.status.is_none() {
            self.status = Some(self.new_status_indicator());
            self.sync_status_inline_message();
            self.request_redraw();
        }
    }

    pub(crate) fn new_status_indicator(&self) -> StatusIndicatorWidget {
        let mut status = StatusIndicatorWidget::new(
            self.app_event_tx.clone(),
            self.frame_requester.clone(),
            self.animations_enabled,
            self.effects,
        );
        status.set_interrupt_binding(
            self.keymap
                .primary_hint(KeymapContext::Chat, "interrupt_turn"),
        );
        status
    }

    pub(crate) fn set_interrupt_hint_visible(&mut self, visible: bool) {
        if let Some(status) = self.status.as_mut() {
            status.set_interrupt_hint_visible(visible);
            self.request_redraw();
        }
    }

    pub(crate) fn set_context_window(&mut self, percent: Option<i64>, used_tokens: Option<i64>) {
        if self.context_window_percent == percent && self.context_window_used_tokens == used_tokens
        {
            return;
        }

        self.context_window_percent = percent;
        self.context_window_used_tokens = used_tokens;
        self.composer
            .set_context_window(percent, self.context_window_used_tokens);
        self.request_redraw();
    }

    pub(crate) fn set_context_window_hidden(&mut self, hidden: bool) {
        self.composer.set_context_window_hidden(hidden);
        self.request_redraw();
    }

    /// Show a generic list selection view with the provided items.
    pub(crate) fn show_selection_view(
        &mut self,
        mut params: list_selection_view::SelectionViewParams,
    ) {
        self.apply_standard_popup_hint(&mut params);
        let view = list_selection_view::ListSelectionView::new(
            params,
            self.app_event_tx.clone(),
            self.keymap.list.clone(),
        );
        self.push_view(Box::new(view));
    }

    fn apply_standard_popup_hint(&self, params: &mut list_selection_view::SelectionViewParams) {
        // Configured list actions take precedence over optional row shortcuts.
        for item in &mut params.items {
            if item.secondary_action.as_ref().is_some_and(|secondary| {
                let (code, modifiers) = secondary.key.parts();
                self.keymap
                    .list
                    .action_for(KeyEvent::new(code, modifiers))
                    .is_some()
            }) {
                item.secondary_action = None;
            }
        }
        if !params.allow_cancel {
            if params.footer_hint.is_none()
                || params.footer_hint.as_ref() == Some(&popup_consts::standard_popup_hint_line())
            {
                params.footer_hint = None;
            }
            return;
        }
        if params.footer_hint.is_none()
            || params.footer_hint.as_ref() == Some(&popup_consts::standard_popup_hint_line())
        {
            params.footer_hint = Some(popup_consts::picker_hint_line_for_keymap(&self.keymap.list));
        }
    }

    /// Replace the active selection view when it matches `view_id`.
    pub(crate) fn replace_selection_view_if_active(
        &mut self,
        view_id: &'static str,
        mut params: list_selection_view::SelectionViewParams,
    ) -> bool {
        let is_match = self
            .view_stack
            .last()
            .is_some_and(|view| view.view_id() == Some(view_id));
        if !is_match {
            return false;
        }

        let search_query = if params.is_searchable {
            self.view_stack
                .last()
                .and_then(|view| view.search_query())
                .map(str::to_string)
        } else {
            None
        };
        self.view_stack.pop();
        self.apply_standard_popup_hint(&mut params);
        let mut view = list_selection_view::ListSelectionView::new(
            params,
            self.app_event_tx.clone(),
            self.keymap.list.clone(),
        );
        if let Some(search_query) = search_query {
            view.set_search_query(search_query);
        }
        self.push_view(Box::new(view));
        true
    }

    /// Replace the newest matching selection view without disturbing views stacked above it.
    /// Preserve pending parent cleanup when an already-open child is accepted.
    pub(crate) fn replace_selection_view_if_present(
        &mut self,
        view_id: &'static str,
        mut params: list_selection_view::SelectionViewParams,
    ) -> bool {
        let Some(index) = self
            .view_stack
            .iter()
            .rposition(|view| view.view_id() == Some(view_id))
        else {
            return false;
        };

        let replaces_active_view = index + 1 == self.view_stack.len();
        self.apply_standard_popup_hint(&mut params);
        let mut view = list_selection_view::ListSelectionView::new(
            params,
            self.app_event_tx.clone(),
            self.keymap.list.clone(),
        );
        view.dismiss_after_child_accept = self.view_stack[index].dismiss_after_child_accept();
        self.view_stack[index] = Box::new(view);
        if replaces_active_view {
            self.key_chord_reset_requested = true;
            self.schedule_active_view_frame();
        }
        self.request_redraw();
        true
    }

    pub(crate) fn replace_view_if_present(
        &mut self,
        view_id: &'static str,
        view: Box<dyn BottomPaneView>,
    ) {
        if let Some(index) = self
            .view_stack
            .iter()
            .rposition(|existing| existing.view_id() == Some(view_id))
        {
            self.view_stack[index] = view;
            self.request_redraw();
        }
    }

    pub(crate) fn list_keymap(&self) -> crate::keymap::ListKeymap {
        self.keymap.list.clone()
    }

    /// Replace one or more active views whose IDs are in `view_ids` with a
    /// generic list selection view.
    pub(crate) fn replace_active_views_with_selection_view(
        &mut self,
        view_ids: &[&'static str],
        mut params: list_selection_view::SelectionViewParams,
    ) -> bool {
        let is_match = self
            .view_stack
            .last()
            .and_then(|view| view.view_id())
            .is_some_and(|view_id| view_ids.contains(&view_id));
        if !is_match {
            return false;
        }

        while self
            .view_stack
            .last()
            .and_then(|view| view.view_id())
            .is_some_and(|view_id| view_ids.contains(&view_id))
        {
            self.view_stack.pop();
        }
        self.apply_standard_popup_hint(&mut params);
        let view = list_selection_view::ListSelectionView::new(
            params,
            self.app_event_tx.clone(),
            self.keymap.list.clone(),
        );
        self.push_view(Box::new(view));
        true
    }

    pub(crate) fn selected_index_for_active_view(&self, view_id: &'static str) -> Option<usize> {
        self.view_stack
            .last()
            .filter(|view| view.view_id() == Some(view_id))
            .and_then(|view| view.selected_index())
    }

    pub(crate) fn selection_toggle_states_for_active_view(
        &self,
        view_id: &'static str,
    ) -> Option<Vec<Option<SelectionToggleState>>> {
        self.view_stack
            .last()
            .filter(|view| view.view_id() == Some(view_id))
            .map(|view| view.selection_toggle_states())
    }

    pub(crate) fn complete_selection_toggle_for_active_view(
        &mut self,
        view_id: &'static str,
        index: usize,
    ) {
        if let Some(view) = self
            .view_stack
            .last_mut()
            .filter(|view| view.view_id() == Some(view_id))
        {
            view.complete_selection_toggle(index);
        }
    }

    pub(crate) fn selected_index_for_present_view(&self, view_id: &'static str) -> Option<usize> {
        self.view_stack
            .iter()
            .rfind(|view| view.view_id() == Some(view_id))
            .and_then(|view| view.selected_index())
    }

    pub(crate) fn active_tab_id_for_active_view(&self, view_id: &'static str) -> Option<&str> {
        self.view_stack
            .last()
            .filter(|view| view.view_id() == Some(view_id))
            .and_then(|view| view.active_tab_id())
    }

    /// Forward a suggestion to its matching prompt, even beneath another view.
    pub(crate) fn apply_text_suggestion(
        &mut self,
        request_id: uuid::Uuid,
        suggestion: Option<&str>,
    ) -> bool {
        let changed = self
            .view_stack
            .iter_mut()
            .rev()
            .any(|view| view.apply_text_suggestion(request_id, suggestion));

        if changed {
            self.request_redraw();
        }

        changed
    }

    pub(crate) fn dismiss_active_view_if_id(&mut self, view_id: &'static str) -> bool {
        let is_match = self
            .view_stack
            .last()
            .is_some_and(|view| view.view_id() == Some(view_id));
        if !is_match {
            return false;
        }

        self.key_chord_reset_requested = true;
        self.view_stack.pop();
        self.request_redraw();
        true
    }

    /// Dismiss the newest matching view without disturbing views stacked above it.
    pub(crate) fn dismiss_view_by_id(&mut self, view_id: &'static str) -> bool {
        let Some(index) = self
            .view_stack
            .iter()
            .rposition(|view| view.view_id() == Some(view_id))
        else {
            return false;
        };

        let removed_active_view = index + 1 == self.view_stack.len();
        self.view_stack.remove(index);
        if removed_active_view {
            self.key_chord_reset_requested = true;
            self.schedule_active_view_frame();
        }
        self.request_redraw();
        true
    }

    /// Update the pending-input preview shown above the composer.
    pub(crate) fn set_pending_input_preview(
        &mut self,
        queued: Vec<String>,
        pending_steers: Vec<String>,
        rejected_steers: Vec<String>,
    ) {
        self.pending_input_preview.pending_steers = pending_steers;
        self.pending_input_preview.rejected_steers = rejected_steers;
        self.pending_input_preview.queued_messages = queued;
        self.request_redraw();
    }

    /// Update the inactive-thread approval list shown above the composer.
    pub(crate) fn set_pending_thread_approvals(&mut self, threads: Vec<String>) {
        if self.pending_thread_approvals.set_threads(threads) {
            self.request_redraw();
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_thread_approvals(&self) -> &[String] {
        self.pending_thread_approvals.threads()
    }

    /// Update the unified-exec process set and refresh whichever summary surface is active.
    ///
    /// The summary may be displayed inline in the status row or as a dedicated
    /// footer row depending on whether a status indicator is currently visible.
    pub(crate) fn set_unified_exec_processes(&mut self, processes: Vec<String>) {
        if self.unified_exec_footer.set_processes(processes) {
            self.sync_status_inline_message();
            self.request_redraw();
        }
    }

    /// Update hook activity after the lifecycle reveal delay, even outside a turn.
    pub(crate) fn set_hook_status_message(&mut self, message: Option<String>) {
        if self.hook_status_message == message {
            return;
        }

        self.hook_status_message = message;
        if self.hook_status_message.is_some() && self.status.is_none() && self.is_task_running() {
            self.ensure_status_indicator();
        } else {
            self.sync_status_inline_message();
            self.request_redraw();
        }
    }

    /// Copy background activity and hook text into the active status row, if any.
    ///
    /// This keeps status-line inline text synchronized without forcing the
    /// standalone unified-exec footer row to be visible.
    fn sync_status_inline_message(&mut self) {
        if let Some(status) = self.status.as_mut() {
            status.update_inline_message(self.unified_exec_footer.summary_text());
            status.update_hook_status_message(self.hook_status_message.clone());
        }
    }

    pub(crate) fn composer_is_empty(&self) -> bool {
        self.composer.is_empty()
    }

    pub(crate) fn accepts_reconnect_shortcut(&self) -> bool {
        self.composer.accepts_reconnect_shortcut()
    }

    pub(crate) fn composer_is_vim_enabled(&self) -> bool {
        self.composer.is_vim_enabled()
    }

    pub(crate) fn composer_should_handle_vim_insert_escape(&self, key_event: KeyEvent) -> bool {
        self.composer.should_handle_vim_insert_escape(key_event)
    }

    pub(crate) fn is_task_running(&self) -> bool {
        self.is_task_running
    }

    pub(crate) fn take_painted_steer_hint(&self) -> bool {
        self.pending_input_preview.painted_steer_hint.take()
    }

    pub(crate) fn should_interrupt_running_task(&self, key_event: KeyEvent) -> bool {
        self.keymap.chat.interrupt_turn.is_pressed(key_event)
            && !(self.shortcut_overlay_visible()
                && key_hint::plain(KeyCode::Esc).is_press(key_event))
            && self.is_task_running
            && !(key_event.code == KeyCode::Esc && self.composer.is_agent_command())
            && self.no_modal_or_popup_active()
            && !self.composer_should_handle_vim_insert_escape(key_event)
    }

    pub(crate) fn terminal_title_requires_action(&self) -> bool {
        self.questions
            .as_ref()
            .is_some_and(|q| q.unanswered_count() > 0)
            || self
                .active_view()
                .is_some_and(bottom_pane_view::BottomPaneView::terminal_title_requires_action)
    }

    /// Include requests behind a picker or delayed while the user is typing.
    /// Async questions only block once the agent is no longer running.
    pub(crate) fn program_status_blocked_kind(&self) -> Option<ProgramStatusKind> {
        self.view_stack
            .iter()
            .rev()
            .filter(|view| !view.is_complete())
            .find_map(|view| view.program_status_blocked_kind())
            .or_else(|| {
                self.delayed_user_input
                    .as_ref()
                    .and_then(|view| view.program_status_blocked_kind())
            })
            .or_else(|| {
                self.delayed_approval_requests
                    .front()
                    .map(|delayed| delayed.request.program_status_blocked_kind())
            })
            .or_else(|| {
                (!self.is_task_running()
                    && self
                        .questions
                        .as_ref()
                        .is_some_and(|questions| questions.unanswered_count() > 0))
                .then_some(ProgramStatusKind::Question)
            })
    }

    pub(crate) fn has_centered_view(&self) -> bool {
        self.active_view()
            .is_some_and(|view| view.presentation() == ViewPresentation::Centered)
    }

    pub(crate) fn has_active_view(&self) -> bool {
        self.warnings_view.is_some() || self.has_active_modal()
    }

    /// Warnings own input without replacing the composer with an interactive modal.
    pub(crate) fn has_active_modal(&self) -> bool {
        !self.view_stack.is_empty()
    }

    pub(crate) fn active_view_accepts_input_when_disconnected(&self) -> bool {
        self.active_view()
            .is_some_and(BottomPaneView::accepts_input_when_disconnected)
    }

    pub(crate) fn active_view_will_interrupt_turn_on_key_event(&self, key_event: KeyEvent) -> bool {
        self.is_task_running
            && self
                .active_view()
                .is_some_and(|view| view.will_interrupt_turn_on_key_event(key_event))
    }

    pub(crate) fn active_view_id(&self) -> Option<&'static str> {
        self.view_stack.last().and_then(|view| view.view_id())
    }

    /// Return true when the pane is in the regular composer state without any
    /// overlays or popups and not running a task. This is the safe context to
    /// use Esc-Esc for backtracking from the main view.
    pub(crate) fn is_normal_backtrack_mode(&self) -> bool {
        !self.is_task_running
            && !self.shortcut_overlay_visible()
            && self.can_launch_external_editor()
            && !self.inline_banner_accepts_dismissal()
    }

    pub(crate) fn shortcut_overlay_visible(&self) -> bool {
        self.no_modal_or_popup_active() && self.composer.shortcut_overlay_visible()
    }

    pub(crate) fn handle_shortcut_view_key(&mut self, key: KeyEvent) -> bool {
        let handled = self.composer.handle_shortcut_view_key(key);
        if handled {
            self.request_redraw();
        }
        handled
    }

    /// Return true when no popups or modal views are active, regardless of task state.
    pub(crate) fn can_launch_external_editor(&self) -> bool {
        self.completion_can_yield_focus() && !self.composer.popup_active()
    }

    /// A hidden completion popup can yield to another pane. Prompts and queries keep input.
    pub(crate) fn completion_can_yield_focus(&self) -> bool {
        !self.has_active_view()
            && !self.composer.query_active()
            && !self.questions.as_ref().is_some_and(|q| q.expanded)
    }

    /// Returns true when the bottom pane has no active modal view and no active composer popup.
    ///
    /// This is the UI-level definition of "no modal/popup is active" for key routing decisions.
    /// It intentionally does not include task state, since some actions are safe while a task is
    /// running and some are not.
    pub(crate) fn no_modal_or_popup_active(&self) -> bool {
        self.can_launch_external_editor()
    }

    pub(crate) fn clear_composer_selection(&mut self) {
        self.composer.clear_mouse_selection();
    }

    pub(crate) fn end_composer_drag(&mut self) {
        self.composer.end_mouse_drag();
    }

    pub(crate) fn cancel_composer_primary(&mut self) {
        self.composer.cancel_primary();
    }

    pub(crate) fn finish_composer_copy(
        &mut self,
        completion: &(u64, crate::clipboard_copy::worker::CopyResult),
        visible: bool,
    ) -> Option<usize> {
        let current = visible && !self.has_active_view();
        self.composer.finish_copy(completion, current)
    }

    pub(crate) fn copy_composer_selection(
        &mut self,
        event: &crate::tui::TuiEvent,
        copy: impl FnOnce(&str) -> Result<crate::clipboard_copy::CopyStatus, String>,
    ) -> Option<(usize, Result<crate::clipboard_copy::CopyStatus, String>)> {
        if self.has_active_view() || self.questions.as_ref().is_some_and(|q| q.expanded) {
            return None;
        }
        self.composer.copy_selection(event, copy)
    }

    pub(crate) fn copy_composer_selection_on_release(
        &mut self,
        event: crossterm::event::MouseEvent,
        selection_copy: crate::tui::SelectionCopy,
        copy: impl FnOnce(
            &str,
            crate::tui::SelectionCopy,
        ) -> (
            crate::clipboard_copy::worker::CopyResult,
            Option<std::sync::Arc<()>>,
        ),
    ) -> Option<(usize, Option<crate::clipboard_copy::worker::CopyResult>)> {
        if self.has_active_view() || self.questions.as_ref().is_some_and(|q| q.expanded) {
            return None;
        }
        self.composer
            .copy_selection_on_release(event, selection_copy, copy)
    }

    pub(crate) fn clipboard_paste_target(
        &self,
        shortcut: Option<KeyCode>,
    ) -> Option<ClipboardPasteTarget> {
        if self.has_active_view() || (shortcut.is_none() && !self.no_modal_or_popup_active()) {
            return None;
        }
        self.composer.clipboard_paste_target(shortcut)
    }

    pub(crate) fn prepare_composer_mouse(&mut self, event: crossterm::event::MouseEvent) -> bool {
        if event.kind != crossterm::event::MouseEventKind::Moved {
            self.view_transition_key_guard = None;
        }
        if self.has_active_view() || self.questions.as_ref().is_some_and(|q| q.expanded) {
            self.composer.end_mouse_drag();
            return false;
        }
        self.composer.prepare_mouse(event)
    }

    pub(crate) fn handle_composer_mouse(&mut self, event: crossterm::event::MouseEvent) -> bool {
        let handled = self.composer.handle_mouse(event);
        if handled {
            self.record_composer_activity_at(Instant::now());
        }
        handled
    }

    pub(crate) fn show_view(&mut self, view: Box<dyn BottomPaneView>) {
        self.push_view(view);
    }

    pub(crate) fn suppress_current_view_key_until_release(
        &mut self,
        key: KeyBinding,
        activated_at: Instant,
        suppression: ActivationKeySuppression,
    ) {
        let reported_repeats_only = match suppression {
            ActivationKeySuppression::ViewTransition => self.enhanced_keys_supported,
            ActivationKeySuppression::ReportedRepeats => true,
            ActivationKeySuppression::PressOnlyFallback => self.reports_key_releases(),
        };
        self.view_transition_key_guard = Some(ActivationKeyGuard::new_at(
            key,
            activated_at,
            reported_repeats_only,
        ));
    }

    pub(crate) fn reports_key_releases(&self) -> bool {
        self.enhanced_keys_supported && crate::tui::reports_key_releases()
    }

    pub(crate) fn consume_view_transition_key_event(&mut self, key_event: KeyEvent) -> bool {
        self.consume_view_transition_key(KeyBinding::from_event(key_event), key_event.kind)
    }

    fn consume_view_transition_key(&mut self, key: KeyBinding, kind: KeyEventKind) -> bool {
        let Some(guard) = self.view_transition_key_guard.as_mut() else {
            return false;
        };
        let consumed = guard.consume(key, kind);
        if !guard.is_active() {
            self.view_transition_key_guard = None;
        }
        consumed
    }

    /// Show a text prompt with the composer's current editing preferences.
    pub(crate) fn show_text_prompt(&mut self, mut view: custom_prompt_view::CustomPromptView) {
        view.set_keymap_bindings(&self.keymap);
        if self.composer_is_vim_enabled() {
            view.enable_vim_in_insert_mode();
        }
        self.push_view(Box::new(view));
    }

    /// Called when the agent requests user approval.
    pub fn push_approval_request(&mut self, request: ApprovalRequest, features: &Features) {
        let request = if let Some(view) = self.view_stack.last_mut() {
            match view.try_consume_approval_request(request) {
                Some(request) => request,
                None => {
                    self.request_redraw();
                    return;
                }
            }
        } else {
            request
        };

        let now = Instant::now();
        if self.has_delayed_prompt() || self.prompt_delay_remaining(now).is_some() {
            self.delayed_approval_requests
                .push_back(DelayedApprovalRequest {
                    request,
                    features: features.clone(),
                });
            self.maybe_show_delayed_prompts_at(now);
        } else {
            // No recent composer activity, so show the approval modal immediately.
            let modal = ApprovalOverlay::new(
                request,
                self.app_event_tx.clone(),
                features.clone(),
                self.keymap.approval.clone(),
                self.keymap.list.clone(),
            );
            self.pause_status_timer_for_modal();
            self.push_view(Box::new(modal));
        }
    }

    /// Called when the agent requests user input.
    pub fn push_user_input_request(&mut self, request: ToolRequestUserInputParams) {
        let request = if let Some(view) = self.view_stack.last_mut() {
            match view.try_consume_user_input_request(request) {
                Some(request) => request,
                None => {
                    self.request_redraw();
                    return;
                }
            }
        } else {
            request
        };

        let now = Instant::now();
        if let Some(question) = &mut self.delayed_user_input {
            question.try_consume_user_input_request(request);
            self.maybe_show_delayed_prompts_at(now);
            return;
        }
        let starts_with_options = request
            .questions
            .first()
            .is_some_and(RequestUserInputOverlay::has_numbered_options);
        let modal = Box::new(RequestUserInputOverlay::new_with_keymap(
            request,
            self.app_event_tx.clone(),
            self.has_input_focus,
            self.enhanced_keys_supported,
            self.disable_paste_burst,
            self.keymap.clone(),
        ));
        if starts_with_options
            && (self.key_chord_pending || self.prompt_delay_remaining(now).is_some())
        {
            self.delayed_user_input = Some(modal);
            self.maybe_show_delayed_prompts_at(now);
        } else {
            self.show_user_input_request(modal);
        }
    }

    fn show_user_input_request(&mut self, modal: Box<RequestUserInputOverlay>) {
        self.pause_status_timer_for_modal();
        self.set_composer_input_enabled(
            /*enabled*/ false,
            Some("Answer the questions to continue.".to_string()),
        );
        self.push_view(modal);
    }

    pub(crate) fn push_mcp_server_elicitation_request(
        &mut self,
        request: McpServerElicitationFormRequest,
    ) {
        let request = if let Some(view) = self.view_stack.last_mut() {
            match view.try_consume_mcp_server_elicitation_request(request) {
                Some(request) => request,
                None => {
                    self.request_redraw();
                    return;
                }
            }
        } else {
            request
        };

        if let Some(tool_suggestion) = request.tool_suggestion()
            && let Some(install_url) = tool_suggestion.install_url.clone()
        {
            let Some(install_url) = app_link_view::validate_external_url(
                &install_url,
                /*require_chatgpt_host*/ false,
            ) else {
                self.app_event_tx.resolve_elicitation(
                    request.thread_id(),
                    request.server_name().to_string(),
                    request.request_id().clone(),
                    codex_app_server_protocol::McpServerElicitationAction::Decline,
                    /*content*/ None,
                    /*meta*/ None,
                );
                return;
            };
            let suggestion_type = match tool_suggestion.suggest_type {
                mcp_server_elicitation::ToolSuggestionType::Install => {
                    AppLinkSuggestionType::Install
                }
                mcp_server_elicitation::ToolSuggestionType::Enable => AppLinkSuggestionType::Enable,
            };
            let is_installed = matches!(
                tool_suggestion.suggest_type,
                mcp_server_elicitation::ToolSuggestionType::Enable
            );
            let view = AppLinkView::new_with_keymap(
                AppLinkViewParams {
                    app_id: tool_suggestion.tool_id.clone(),
                    title: tool_suggestion.tool_name.clone(),
                    description: None,
                    instructions: match suggestion_type {
                        AppLinkSuggestionType::Install => {
                            "Install this app in your browser, then return here.".to_string()
                        }
                        AppLinkSuggestionType::Enable => {
                            "Enable this app to use it for the current request.".to_string()
                        }
                        AppLinkSuggestionType::Auth => unreachable!(
                            "auth uses URL mode elicitation, not tool suggestion forms"
                        ),
                        AppLinkSuggestionType::ExternalAction => unreachable!(
                            "external actions use URL mode elicitation, not tool suggestion forms"
                        ),
                    },
                    url: install_url.into(),
                    is_installed,
                    is_enabled: false,
                    suggest_reason: Some(tool_suggestion.suggest_reason.clone()),
                    suggestion_type: Some(suggestion_type),
                    elicitation_target: Some(AppLinkElicitationTarget {
                        thread_id: request.thread_id(),
                        server_name: request.server_name().to_string(),
                        request_id: request.request_id().clone(),
                    }),
                },
                self.app_event_tx.clone(),
                self.keymap.list.clone(),
            );
            self.pause_status_timer_for_modal();
            self.set_composer_input_enabled(
                /*enabled*/ false,
                Some("Respond to the tool suggestion to continue.".to_string()),
            );
            self.push_view(Box::new(view));
            return;
        }

        let modal = McpServerElicitationOverlay::new_with_keymap(
            request,
            self.app_event_tx.clone(),
            self.has_input_focus,
            self.enhanced_keys_supported,
            self.disable_paste_burst,
            self.keymap.clone(),
        );
        self.pause_status_timer_for_modal();
        self.set_composer_input_enabled(
            /*enabled*/ false,
            Some("Respond to the MCP server request to continue.".to_string()),
        );
        self.push_view(Box::new(modal));
    }

    pub(crate) fn dismiss_app_server_request(
        &mut self,
        request: &ResolvedAppServerRequest,
    ) -> bool {
        let delayed_len = self.delayed_approval_requests.len();
        self.delayed_approval_requests
            .retain(|delayed| !delayed.request.matches_resolved_request(request));
        let mut delayed_changed = self.delayed_approval_requests.len() != delayed_len;
        if let Some(question) = &mut self.delayed_user_input {
            delayed_changed |= question.dismiss_app_server_request(request);
            if question.is_complete() {
                self.delayed_user_input = None;
            }
        }

        let mut view_changed = false;
        let mut completed_indices = Vec::new();
        for index in (0..self.view_stack.len()).rev() {
            let view = &mut self.view_stack[index];
            if !view.dismiss_app_server_request(request) {
                continue;
            }
            view_changed = true;
            if view.is_complete() {
                completed_indices.push(index);
            }
        }
        if !delayed_changed && !view_changed {
            return false;
        }
        for index in completed_indices {
            self.view_stack.remove(index);
        }
        if view_changed {
            self.on_view_stack_depth_decreased();
        }
        self.request_redraw();
        true
    }

    fn on_active_view_complete(&mut self) {
        self.resume_status_timer_after_modal();
        self.set_composer_input_enabled(/*enabled*/ true, /*placeholder*/ None);
    }

    fn pause_status_timer_for_modal(&mut self) {
        self.status_timer.pause_at(Instant::now());
    }

    fn resume_status_timer_after_modal(&mut self) {
        self.status_timer.resume_at(Instant::now());
        self.request_redraw();
    }

    /// Height (terminal rows) required by the current bottom pane.
    pub(crate) fn request_redraw(&self) {
        self.frame_requester.schedule_frame();
    }

    pub(crate) fn request_redraw_in(&self, dur: Duration) {
        self.frame_requester.schedule_frame_in(dur);
    }

    // --- History helpers ---

    pub(crate) fn set_history_metadata(
        &mut self,
        thread_id: ThreadId,
        log_id: u64,
        entry_count: usize,
    ) {
        self.thread_id = Some(thread_id);
        self.composer
            .set_history_metadata(thread_id, log_id, entry_count);
    }

    pub(crate) fn flush_paste_burst_if_due(&mut self) -> bool {
        // The app skips pre_draw_tick while capturing a paste burst.
        self.tick_delayed_question_at(Instant::now());
        // Every editor can retain buffered input after losing focus. Flush all
        // of them, matching the buffers that can defer drawing below.
        let mut flushed = self.composer.flush_paste_burst_if_due();
        if let Some(view) = self.view_stack.last_mut() {
            flushed |= view.flush_paste_burst_if_due();
        }
        if let Some(questions) = &mut self.questions {
            flushed |= questions.flush_paste_burst_if_due();
        }
        flushed
    }

    /// Commit accepted typing before snapshotting the target of an asynchronous paste.
    pub(crate) fn prepare_composer_clipboard_paste(&mut self) {
        self.composer.flush_pending_paste_burst();
        if !self.composer.is_vim_enabled() {
            self.composer.finish_edit();
        }
    }

    pub(crate) fn is_in_paste_burst(&self) -> bool {
        self.view_stack
            .last()
            .is_some_and(|view| view.is_in_paste_burst())
            || self
                .questions
                .as_deref()
                .is_some_and(bottom_pane_view::BottomPaneView::is_in_paste_burst)
            || self.composer.is_in_paste_burst()
    }

    pub(crate) fn on_history_lookup_response(&mut self, response: HistoryLookupResponse) {
        let mut updated = false;
        for composer in std::iter::once(&mut self.composer)
            .chain(self.questions.iter_mut().map(|q| &mut q.composer))
        {
            updated |= match response.clone() {
                HistoryLookupResponse::Entry {
                    offset,
                    log_id,
                    entry,
                } => composer.on_history_entry_response(log_id, offset, entry),
                HistoryLookupResponse::Batch {
                    cursor,
                    log_id,
                    entries,
                    next_older_cursor,
                } => composer.on_history_batch_response(log_id, cursor, entries, next_older_cursor),
                HistoryLookupResponse::BatchError { cursor, log_id } => {
                    composer.on_history_batch_error(log_id, cursor)
                }
            };
        }
        if updated {
            self.request_redraw();
        }
    }

    pub(crate) fn record_local_user_message_history(&mut self, entry: HistoryEntry) {
        self.composer.record_local_user_message_history(entry);
    }

    pub(crate) fn record_replayed_user_message_history(&mut self, entry: HistoryEntry) {
        self.composer.record_replayed_user_message_history(entry);
    }

    pub(crate) fn on_file_search_result(&mut self, query: String, matches: Vec<FileMatch>) {
        self.composer.on_file_search_result(query, matches);
        self.request_redraw();
    }

    /// Settle typing before an accepted handoff image without starting shell mode.
    pub(crate) fn settle_before_handoff_image(&mut self) {
        self.composer
            .flush_pending_input_with_shell_prefix(ShellPrefixHandling::Literal);
    }

    pub(crate) fn attach_image(&mut self, path: PathBuf) {
        if !self.has_active_view() {
            self.composer.attach_image(path);
            self.request_redraw();
        }
    }

    #[cfg(test)]
    pub(crate) fn take_recent_submission_images(&mut self) -> Vec<PathBuf> {
        self.composer.take_recent_submission_images()
    }

    pub(crate) fn take_recent_submission_images_with_placeholders(
        &mut self,
    ) -> Vec<LocalImageAttachment> {
        self.composer
            .take_recent_submission_images_with_placeholders()
    }

    pub(crate) fn prepare_inline_args_submission(
        &mut self,
        record_history: bool,
    ) -> Option<(String, Vec<TextElement>)> {
        self.composer.prepare_inline_args_submission(record_history)
    }

    fn as_renderable(&'_ self) -> RenderableItem<'_> {
        self.as_renderable_with_options(ComposerRenderOptions::default())
    }

    pub(crate) fn as_renderable_with_options<'a>(
        &'a self,
        options: ComposerRenderOptions<'a>,
    ) -> RenderableItem<'a> {
        self.renderable_for_views(options, &self.view_stack)
    }

    pub(crate) fn centered_dialog(&self) -> Option<CenteredView<'_>> {
        self.active_view()
            .filter(|view| {
                !self.warnings_active() && view.presentation() == ViewPresentation::Centered
            })
            .map(CenteredView)
    }

    pub(crate) fn backdrop_with_options<'a>(
        &'a self,
        mut options: ComposerRenderOptions<'a>,
    ) -> RenderableItem<'a> {
        let views = if self.centered_dialog().is_some() {
            options.is_dialog_backdrop = true;
            &self.view_stack[..self.view_stack.len() - 1]
        } else {
            &self.view_stack
        };
        self.renderable_for_views(options, views)
    }

    fn renderable_for_views<'a>(
        &'a self,
        mut options: ComposerRenderOptions<'a>,
        views: &'a [Box<dyn BottomPaneView>],
    ) -> RenderableItem<'a> {
        if self.warnings_active()
            && let Some(warnings) = &self.warnings_view
        {
            return RenderableItem::Borrowed(warnings);
        }
        if (self.is_task_running || !self.view_stack.is_empty())
            && let Some(banner) = &self.inline_banner
        {
            banner.visible.set(false);
        }
        if let Some(view) = views.last() {
            if view.presentation() == ViewPresentation::Centered {
                RenderableItem::Owned(Box::new(view_stack::ViewStack(views)))
            } else {
                RenderableItem::Borrowed(view.as_ref())
            }
        } else {
            let mut flex = FlexRenderable::new();
            if let Some(banner) = self
                .inline_banner
                .as_ref()
                .filter(|_| !self.is_task_running)
            {
                flex.push(/*flex*/ 0, RenderableItem::Borrowed(banner));
            }
            if let Some(status) = self.status_widget() {
                flex.push(
                    /*flex*/ 0,
                    RenderableItem::Owned(Box::new(status.with_timer(&self.status_timer))),
                );
            }
            if self.status.is_none()
                && let Some(message) = &self.hook_status_message
            {
                flex.push(
                    /*flex*/ 0,
                    RenderableItem::Owned(Box::new(hook_status::HookStatus {
                        message,
                        animations_enabled: self.animations_enabled && self.effects.shimmer,
                    })),
                );
            }
            // Avoid double-surfacing the same summary and avoid adding an extra
            // row while the status line is already visible.
            if self.status_widget().is_none() && !self.unified_exec_footer.is_empty() {
                flex.push(
                    /*flex*/ 0,
                    RenderableItem::Borrowed(&self.unified_exec_footer),
                );
            }
            let has_pending_thread_approvals = !self.pending_thread_approvals.is_empty();
            let has_questions = self
                .questions
                .as_ref()
                .is_some_and(|q| q.unanswered_count() > 0);
            let has_pending_input = has_questions
                || !self.pending_input_preview.queued_messages.is_empty()
                || !self.pending_input_preview.pending_steers.is_empty()
                || !self.pending_input_preview.rejected_steers.is_empty();
            let has_status_or_footer = self.status_widget().is_some()
                || self.hook_status_message.is_some()
                || !self.unified_exec_footer.is_empty();
            let has_inline_previews = has_pending_thread_approvals || has_pending_input;
            if !has_inline_previews
                && self.status_widget().is_some()
                && let Some(tip) = options.working_tip
            {
                flex.push(/*flex*/ 1, RenderableItem::Borrowed(tip));
            }
            if has_inline_previews && has_status_or_footer {
                flex.push(/*flex*/ 0, RenderableItem::Owned("".into()));
            }
            flex.push(
                /*flex*/ 1,
                RenderableItem::Borrowed(&self.pending_thread_approvals),
            );
            if has_pending_thread_approvals && has_pending_input {
                flex.push(/*flex*/ 0, RenderableItem::Owned("".into()));
            }
            flex.push(
                /*flex*/ 1,
                if has_questions {
                    RenderableItem::Owned(Box::new(
                        pending_input_preview::PendingInputPreviewContent(
                            &self.pending_input_preview,
                        ),
                    ))
                } else {
                    RenderableItem::Borrowed(&self.pending_input_preview)
                },
            );
            let question_editor = self.questions.as_ref().filter(|q| q.expanded);
            // An empty shared gap already separates activity from the composer.
            if !has_inline_previews
                && has_status_or_footer
                && options.composer_gap.is_none_or(|gap| gap.needs_separator)
                && question_editor.is_none_or(|q| q.unanswered_count() > 1)
            {
                flex.push(/*flex*/ 0, RenderableItem::Owned("".into()));
            }
            let question_summary = self.question_summary(Instant::now());
            // History overlays must not clear the status and previews above this composer.
            if options.command_popup_placement == CommandPopupPlacement::Overlay
                && (has_status_or_footer
                    || has_inline_previews
                    || self.inline_banner.is_some()
                    || question_summary.is_some())
            {
                options.command_popup_placement = CommandPopupPlacement::AboveComposer;
            }
            if let Some(summary) = question_summary {
                flex.push(
                    /*flex*/ 0,
                    RenderableItem::Owned(Box::new(Paragraph::new(summary))),
                );
            }
            let mut flex2 = FlexRenderable::new();
            // Clip spacing and hints before activity and previews when the composer is tall.
            let above_composer = if let Some(gap) = options.composer_gap {
                let mut column = FlexRenderable::new();
                if has_status_or_footer {
                    column.push(/*flex*/ 1, RenderableItem::Owned("".into()));
                }
                column.push(/*flex*/ 0, RenderableItem::Owned(flex.into()));
                column.push(/*flex*/ 1, RenderableItem::Borrowed(gap));
                column.into()
            } else {
                flex.into()
            };
            flex2.push(/*flex*/ 1, RenderableItem::Owned(above_composer));
            let composer: RenderableItem<'_> = if let Some(questions) = question_editor {
                RenderableItem::Borrowed(questions.as_ref())
            } else if options.max_height.is_none()
                && options.stream_interrupt_key.is_none()
                && options.image_previews.is_none()
                && options.textarea_right_reserve == 0
                && options.warning_count == 0
                && options.footer.is_none()
                && !options.separate_status_line
                && !options.is_dialog_backdrop
                && options.command_popup_placement == CommandPopupPlacement::AboveComposer
            {
                RenderableItem::Borrowed(&self.composer)
            } else {
                RenderableItem::Owned(Box::new(ChatComposerPresentation {
                    composer: &self.composer,
                    options: self.composer.resolve_render_options(options),
                }))
            };
            flex2.push(/*flex*/ 0, composer);
            RenderableItem::Owned(Box::new(flex2))
        }
    }

    pub(crate) fn show_footer_flash(&mut self, line: Line<'static>, duration: Duration) {
        if self.warnings_active()
            && let Some(view) = &mut self.warnings_view
        {
            view.flash = Some((line.clone(), Instant::now() + duration));
        }
        self.composer.show_footer_flash(line, duration);
        self.request_redraw();
    }

    pub(crate) fn set_status_line(&mut self, status_line: Option<StatusLine>) {
        if self.composer.set_status_line(status_line) {
            self.request_redraw();
        }
    }

    pub(crate) fn set_luna_reserve_active(&mut self, active: bool) {
        if self.composer.set_luna_reserve_active(active) {
            self.request_redraw();
        }
    }

    pub(crate) fn set_status_line_enabled(&mut self, enabled: bool) {
        if self.composer.set_status_line_enabled(enabled) {
            self.request_redraw();
        }
    }

    /// Updates the contextual footer label and requests a redraw only when it changed.
    ///
    /// This keeps the footer plumbing cheap during thread transitions where `App` may recompute
    /// the label several times while the visible thread settles.
    pub(crate) fn set_active_agent_label(&mut self, active_agent_label: Option<String>) {
        if self.composer.set_active_agent_label(active_agent_label) {
            self.request_redraw();
        }
    }

    pub(crate) fn set_side_conversation_context_label(&mut self, label: Option<String>) {
        if self.composer.set_side_conversation_context_label(label) {
            self.request_redraw();
        }
    }
}

struct ChatComposerPresentation<'a> {
    composer: &'a chat_composer::ChatComposer,
    options: ComposerRenderOptions<'a>,
}

impl Renderable for ChatComposerPresentation<'_> {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.composer
            .render_with_options(area, buf, /*mask_char*/ None, self.options);
    }

    fn desired_height(&self, width: u16) -> u16 {
        self.composer
            .desired_height_with_options(width, self.options)
            .min(self.composer.height_budget(width, self.options))
    }

    fn cursor_pos(&self, area: Rect) -> Option<(u16, u16)> {
        self.composer.cursor_pos_with_options(area, self.options)
    }

    fn cursor_style(&self, area: Rect) -> crossterm::cursor::SetCursorStyle {
        if self
            .options
            .footer
            .is_some_and(|footer| footer.is_interactive)
        {
            crossterm::cursor::SetCursorStyle::SteadyBar
        } else {
            self.composer.cursor_style(area)
        }
    }
}

impl Renderable for BottomPane {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.as_renderable().render(area, buf);
    }
    fn desired_height(&self, width: u16) -> u16 {
        self.as_renderable().desired_height(width)
    }
    fn cursor_pos(&self, area: Rect) -> Option<(u16, u16)> {
        self.as_renderable().cursor_pos(area)
    }

    fn cursor_style(&self, area: Rect) -> crossterm::cursor::SetCursorStyle {
        self.as_renderable().cursor_style(area)
    }
}
