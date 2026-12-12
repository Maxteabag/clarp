use clarp_core::tr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    None,
    /// Something needs attention.
    Attention,
    /// An agent's chat (not a pair room) is open.
    Agent,
    /// The list has rows.
    Rows,
    /// The composer can send.
    Send,
    /// The open agent is working (thinking, a tool, compacting).
    Busy,
    /// A voice reply is playing.
    Playing,
    /// The reader has scrolled up from the latest message.
    Behind,
    /// Some chat in the explorer has sub-agents to fold or unfold.
    Folds,
    /// The open chat shows artifact cards.
    Artifacts,
    /// The keyboard is on an artifact card.
    Artifact,
    /// Another window saved a newer layout (the conflict bar shows).
    LayoutWarning,
    /// The selected agent runs background jobs or helpers.
    Work,
    /// The open chat's queue strip lists a message Send now can hand over.
    Queued,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub action: &'static str,
    pub keys: Vec<String>,
    /// In the app's language, made when the bindings are resolved.
    pub label: String,
    /// Shown in the shortcut bar.
    pub hint: bool,
    pub guard: Guard,
    /// Shown in the bar only while this holds too (it runs whenever
    /// `guard` does).
    pub hint_guard: Guard,
    /// Handled by the focused control itself (the composer's Return); the
    /// dispatcher lets it through.
    pub native: bool,
}

fn binding(action: &'static str, keys: &[&str], label: String, hint: bool, guard: Guard, native: bool) -> Binding {
    Binding { action, keys: keys.iter().map(|k| (*k).to_owned()).collect(), label, hint, guard, hint_guard: Guard::None, native }
}

impl Binding {
    fn hinted_while(self, guard: Guard) -> Self {
        Self { hint: true, hint_guard: guard, ..self }
    }
}

/// Text editing keys no binding may take.
pub(super) const RESERVED: &[&str] = &["Ctrl+A", "Ctrl+C", "Ctrl+V", "Ctrl+X", "Ctrl+Z", "Ctrl+Y"];

pub(super) fn parent(state: &str) -> Option<&'static str> {
    Some(match state {
        "main" => "root",
        "workspace" | "settings" | "settings-search" | "updates" | "artifacts" | "artifacts-search" | "teams" | "intentions" | "intentions-search" | "dashboards" | "organization" => "main",
        "navigation" | "composer" | "search" => "workspace",
        "pane" | "sidebar" => "navigation",
        "modal" | "launch" | "blocked" | "hints" => "root",
        // The agent profile: Escape closes it, as any dialog.
        "profile" => "modal",
        _ => return None,
    })
}

pub(super) fn state(name: &str) -> Vec<Binding> {
    use Guard::{Agent, Artifact, Artifacts, Attention, Behind, Busy, Folds, LayoutWarning, None as Always, Playing, Queued, Rows, Send, Work};
    let b = binding;
    match name {
        "main" => vec![
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the editor for every keyboard shortcut.
            b("edit-keymap", &["Ctrl+Alt+,"], tr!("Key bindings"), false, Always, false),
            // The tab bar's workspaces, as a browser's tabs.
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens a new workspace tab with its own pane layout.
            b("new-workspace", &["Ctrl+T"], tr!("New tab"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It switches to the next workspace tab.
            b("next-workspace", &["Ctrl+Tab", "Ctrl+Alt+W"], tr!("Next tab"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It switches to the workspace tab before this one.
            b("previous-workspace", &["Ctrl+Shift+Tab"], tr!("Previous tab"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It opens the app updates (install another build)
            b("update-preview", &["Ctrl+Alt+U"], tr!("verb" => "Update"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the next agent that is waiting for you.
            b("next-attention", &["Ctrl+J"], tr!("Next attention"), true, Attention, false),
            // No keys of their own: for the user to bind (and the switcher).
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the next agent in the list.
            b("next-agent", &[], tr!("Next agent"), false, Rows, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the agent above in the list.
            b("previous-agent", &[], tr!("Previous agent"), false, Rows, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It the orchestrator that routes your messages to agents.
            b("orchestrator", &[], tr!("Orchestrator settings"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It picks the chat's typeface and size for this reading theme, previewed in the chat.
            b("choose-font", &[], tr!("Choose font…"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It goes back to the reading theme's own typeface and size.
            b("reset-font", &[], tr!("Reset font to theme default"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It the Clarp Host this window talks to, and its address and state.
            b("connection", &[], tr!("Host connection"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows every chat in the explorer.
            b("list-all", &[], tr!("Agents: all chats"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows only chats with unread messages in the explorer.
            b("list-unread", &[], tr!("Agents: unread only"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows only the chats whose agent is working now in the explorer.
            b("list-working", &[], tr!("Agents: working"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows only the chats waiting for you: unread, asking a question or holding a decision. Snoozed chats stay out.
            b("list-needs-you", &[], tr!("Agents: needs you"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows only the chats that are idle and read in the explorer.
            b("list-done", &[], tr!("Agents: done"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the chats you snoozed, with when each comes back.
            b("list-snoozed", &[], tr!("Agents: snoozed"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It takes the chat out of Needs you until it gets a new message. Kept on this device.
            b("snooze-chat", &[], tr!("Snooze chat"), false, Agent, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It takes the chat out of Needs you for an hour. Kept on this device.
            b("snooze-chat-hour", &[], tr!("Snooze chat for an hour"), false, Agent, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It takes the chat out of Needs you until later today. Kept on this device.
            b("snooze-chat-today", &[], tr!("Snooze chat until later today"), false, Agent, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It takes the chat out of Needs you until 08:00 tomorrow. Kept on this device.
            b("snooze-chat-morning", &[], tr!("Snooze chat until morning"), false, Agent, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It ends the chat's snooze: it is back in Needs you if it waits for you.
            b("wake-chat", &[], tr!("Wake chat"), false, Agent, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the rooms where agents talk to each other.
            b("list-rooms", &[], tr!("Agent conversations"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows archived agents so you can restore them.
            b("list-archive", &[], tr!("Archived agents"), false, Always, false),
            // Everything about the open agent, from anywhere, typing
            // included (no text field uses Ctrl+I).
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the open agent's profile: its artifacts and images, files, terminal, voice, plan, prompt history, model and backend.
            b("agent-profile", &["Ctrl+I"], tr!("Agent profile"), true, Agent, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the open chat's queue of waiting messages
            b("manage-queue", &[], tr!("Message queue"), false, Agent, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It hides the strip of waiting messages above the composer, or shows it again (the setting Show the queue).
            b("toggle-queue", &[], tr!("Show/hide queue"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It closes the error banner above the chat.
            b("dismiss-error", &[], tr!("Dismiss conversation error"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It closes the warning that another window saved a newer layout.
            b("dismiss-layout-warning", &[], tr!("Dismiss layout warning"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It turns plain-English tool explanations on or off
            b("tool-narration", &[], tr!("Plain-English tools"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It turns the times beside messages on or off
            b("setting:timestampsVisible", &[], tr!("Timestamps on/off"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows or hides the workspace tab bar
            b("setting:workspaceBarVisible", &[], tr!("Workspace bar on/off"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It starts a new chat in another folder.
            b("change-directory", &["Ctrl+Alt+D"], tr!("Change directory"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the command palette
            b("switcher", &["Ctrl+K"], tr!("Commands"), true, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows or hides the explorer (sidebar)
            b("sidebar", &["Ctrl+B"], tr!("Show/hide sidebar"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows or hides the key hints along the bottom of the window.
            b("shortcut-bar", &["Ctrl+Shift+K"], tr!("Show/hide shortcut bar"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It creates a new contact and opens a chat with it.
            b("quick-new-agent", &["Ctrl+Shift+N"], tr!("New contact & chat"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It changes the open contact's name.
            b("rename-agent", &["F2"], tr!("Rename contact"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the hub to start a new agent.
            b("new", &["Ctrl+N"], tr!("New agent"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It starts one of your idle contacts in a new session.
            b("new-contact", &["Ctrl+Alt+N"], tr!("Start contact"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the settings page.
            b("settings", &["Ctrl+,", "Ctrl+4"], tr!("Settings"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It goes to the chats.
            b("chats", &["Ctrl+1"], tr!("Chats"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It goes to the updates feed.
            b("updates", &["Ctrl+2"], tr!("Updates"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It goes to the teams.
            b("teams", &["Ctrl+3"], tr!("Teams"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action (noun), in the shortcut bar, Keys help (?) and the key-binding editor. It lists the agents you opened last, newest first.
            b("recent-agents", &["Ctrl+R"], tr!("keys" => "Recent"), true, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It finds words in the messages of every chat (the Host searches them all where it can, else this computer's chats) and jumps to the message.
            b("search-messages", &["Ctrl+Shift+F"], tr!("Search messages"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the find bar of the open chat (where no chat shows, it searches every chat).
            b("find-in-chat", &["Ctrl+F"], tr!("search.in_chat" => "Search in chat"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It loads the open chat again from the Host.
            b("refresh", &["F5"], tr!("verb" => "Refresh"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It fetches the agent list from the Host now, also while it is retrying after a failure.
            b("refresh-agents", &["Shift+F5"], tr!("Refresh agents"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It turns spoken replies off or on
            b("mute", &["Ctrl+M"], tr!("verb" => "Mute"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows how tool calls appear in the chat
            b("tools", &["Ctrl+Shift+T"], tr!("Tools"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It turns the Host's tool explanations on or off
            b("toggle-explanations", &["Ctrl+Shift+X"], tr!("Tool explanations"), false, Always, false),
            // The chat's zoom on the browser's keys; the whole window's
            // scale (the chats with it) on Ctrl+Alt+PageUp/PageDown/0.
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It draws the chats one step (10%) larger: text, code, cards and spacing, apart from the rest of the window.
            b("chat-zoom-in", &["Ctrl+=", "Ctrl++"], tr!("Zoom in"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It draws the chats one step (10%) smaller, apart from the rest of the window.
            b("chat-zoom-out", &["Ctrl+-"], tr!("Zoom out"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It draws the chats at 100% again.
            b("chat-zoom-reset", &["Ctrl+0"], tr!("Reset zoom"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It draws the whole window one step larger, the chats included.
            b("ui-larger", &["Ctrl+Alt+PageUp"], tr!("Larger"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It draws the whole window one step smaller, the chats included.
            b("ui-smaller", &["Ctrl+Alt+PageDown"], tr!("Smaller"), false, Always, false),
            // i18n: Keys (key context “Everywhere”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It returns the whole window to its usual scale.
            b("ui-reset", &["Ctrl+Alt+0"], tr!("Reset scale"), false, Always, false),
        ],
        "workspace" => vec![
            // Ctrl+E / Ctrl+H reach the explorer and the chat from anywhere,
            // typing included (no Escape first).
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It puts the keyboard on the explorer (the list of chats)
            b("focus-sidebar", &["Ctrl+E"], tr!("Explorer"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It puts the keyboard on the chat
            b("focus-pane", &["Ctrl+H"], tr!("Chat"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It sends the last message that failed again.
            b("retry-message", &["Ctrl+Alt+R"], tr!("Retry failed message"), false, Agent, false),
            // i18n: Keys (key context “Chats”): the name of a key's action (noun), in the shortcut bar, Keys help (?) and the key-binding editor. It scrolls the chat to its newest message.
            b("jump-latest", &["Ctrl+End"], tr!("keys" => "Latest"), true, Behind, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It lets Clarp pick the agent for the message
            b("auto-assign-agent", &["Ctrl+Shift+A"], tr!("Auto assign"), false, Agent, false),
            // The queue strip's first Send now, from the chat or the composer.
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It hands the open chat's first waiting message to the agent now: read into its running turn where the Host offers that (Steer now), else sent ahead of the queue.
            b("send-queued", &["Ctrl+Shift+Return"], tr!("Send now"), true, Queued, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
            b("escape", &["Escape"], tr!("Navigate"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It saves this window's layout over the newer one another window saved.
            b("keep-layout", &["Ctrl+Shift+S"], tr!("Keep this layout"), true, LayoutWarning, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the pane on the left
            b("move-left", &["Ctrl+Alt+Left"], tr!("Left pane"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the pane on the right
            b("move-right", &["Ctrl+Alt+Right"], tr!("Right pane"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the pane above
            b("move-up", &["Ctrl+Alt+Up"], tr!("Upper pane"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the pane below
            b("move-down", &["Ctrl+Alt+Down"], tr!("Lower pane"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the active pane left in the split layout
            b("move-pane-left", &["Ctrl+Alt+Shift+Left"], tr!("Move pane left"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the active pane right in the split layout
            b("move-pane-right", &["Ctrl+Alt+Shift+Right"], tr!("Move pane right"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the active pane up in the split layout
            b("move-pane-up", &["Ctrl+Alt+Shift+Up"], tr!("Move pane up"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the active pane down in the split layout
            b("move-pane-down", &["Ctrl+Alt+Shift+Down"], tr!("Move pane down"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens a second pane to the right.
            b("split-right", &["Ctrl+Alt+V"], tr!("Split right"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens a second pane below.
            b("split-down", &["Ctrl+Alt+S"], tr!("Split down"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It flips the active split between side-by-side and stacked top/bottom.
            b("toggle-split", &["Ctrl+Alt+F"], tr!("Flip split"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It closes the active pane.
            b("close-pane", &["Ctrl+Alt+X"], tr!("Close pane"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It fills the window with the active pane, or restores the split.
            b("zoom", &["Ctrl+Alt+Z"], tr!("Zoom pane"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It makes every pane the same size.
            b("balance", &["Ctrl+Alt+="], tr!("Balance panes"), false, Always, false),
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the agent's CLI, run by its Host, in a terminal.
            b("agent-terminal", &["Ctrl+Alt+T"], tr!("Terminal"), false, Agent, false),
            // i18n: Keys (key context “Chats”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It ends the open agent's session and frees its contact.
            b("release-agent", &["Ctrl+Shift+R"], tr!("verb" => "Release"), false, Agent, false),
            // Stops the agent from anywhere; the bar names it while it works.
            // i18n: Keys (key context “Chats”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It interrupts what the open agent is doing.
            b("stop-agent", &["Ctrl+.", "Ctrl+C"], tr!("verb" => "Stop"), false, Agent, false).hinted_while(Busy),
            // i18n: Keys (key context “Chats”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It records your voice and sends it to the open agent.
            b("talk", &["Ctrl+Shift+Space"], tr!("verb" => "Talk"), false, Agent, false),
            // Link hints, from the composer too.
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It numbers the links on screen; type a number to open one.
            b("link-hints", &["Ctrl+L"], tr!("Open a link"), false, Always, false),
            // The selected agent's jobs and helpers: output, stop. The bar
            // names it while something runs.
            // i18n: Keys (key context “Chats”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the selected agent's background jobs and running helpers: open a job's output, stop a job or a helper. On Updates, every job.
            b("agent-processes", &["Ctrl+Shift+P"], tr!("Processes"), false, Agent, false).hinted_while(Work),
        ],
        "navigation" => vec![
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the next agent that is waiting for you.
            b("next-attention", &["N", "Ctrl+J"], tr!("Next attention"), true, Attention, false),
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It puts the keyboard on the explorer (the list of chats)
            b("focus-sidebar", &["E", "Ctrl+E"], tr!("Explorer"), false, Always, false),
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It puts the keyboard on the chat
            b("focus-pane", &["H", "Ctrl+H"], tr!("Chat"), false, Always, false),
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It puts the keyboard in the composer to type
            b("focus-composer", &["I"], tr!("verb" => "Insert"), false, Agent, false),
            // The keys that matter where the keyboard is; never in a text
            // field, where ? types.
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the keys that matter where the keyboard is, your own bindings included.
            b("help-keys", &["?"], tr!("Keys"), true, Always, false),
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard between the explorer and the chat
            b("toggle-focus", &["Tab", "Shift+Tab"], tr!("Switch focus"), false, Always, false),
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the command palette
            b("switcher", &["Space", "Ctrl+K"], tr!("Commands"), true, Always, false),
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It numbers the links on screen; type a number to open one.
            b("link-hints", &["F", "Ctrl+L"], tr!("Open a link"), false, Always, false),
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
            b("escape", &["Escape"], tr!("Chat"), false, Always, false),
            // Not while typing, where Ctrl+W deletes a word in a terminal.
            // i18n: Keys (key context “Chat and explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It closes this workspace tab; its chats stay in the explorer.
            b("close-workspace", &["Ctrl+W"], tr!("Close tab"), false, Always, false),
        ],
        "pane" => vec![
            // The chat's artifact cards: K from the chat is the lowest card on screen.
            // Capital J and K too: vim mode's j and k scroll.
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the chat's cards (the lowest one on screen)
            b("artifact-previous", &["K", "Shift+K"], tr!("Cards"), true, Artifacts, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the next card in the chat
            b("artifact-next", &["J", "Shift+J"], tr!("Next card"), false, Artifacts, false),
            // O, not Enter: Enter belongs to the composer, where a card's
            // keys never reach.
            // i18n: Keys (key context “Chat”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It opens the card under the keyboard
            b("artifact-open", &["O"], tr!("verb" => "Open"), true, Artifact, false),
            // An HTML report's whole page, pictures and all, in the browser.
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens an HTML report's whole page, pictures and layout included, in a new browser window; Clarp shows plain ones as a quick preview.
            b("open-in-browser", &["B"], tr!("Open in browser"), false, Artifact, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It picks an answer on the card by its number
            b("artifact-choose", &["1", "2", "3", "4", "5", "6", "7", "8", "9"], tr!("Choose"), false, Artifact, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It discards the card under the keyboard
            b("artifact-discard", &["Delete"], tr!("Discard"), false, Artifact, false),
            // A gallery's tiles, an audio clip's position; S stops a clip.
            // i18n: Keys (key context “Chat”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It steps back in a gallery's pictures or an audio clip
            b("artifact-back", &["Left"], tr!("verb" => "Back"), false, Artifact, false),
            // i18n: Keys (key context “Chat”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It steps forward in a gallery's pictures or an audio clip
            b("artifact-forward", &["Right"], tr!("verb" => "Forward"), false, Artifact, false),
            // i18n: Keys (key context “Chat”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It stops the audio clip that is playing
            b("artifact-stop", &["S"], tr!("verb" => "Stop"), false, Artifact, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the pane on the left
            b("move-left", &["Alt+Left", "Ctrl+Alt+Left"], tr!("Left pane"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the pane on the right
            b("move-right", &["Alt+Right", "Ctrl+Alt+Right"], tr!("Right pane"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the pane above
            b("move-up", &["Alt+Up", "Ctrl+Alt+Up"], tr!("Upper pane"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard to the pane below
            b("move-down", &["Alt+Down", "Ctrl+Alt+Down"], tr!("Lower pane"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the active pane left in the split layout
            b("move-pane-left", &["Alt+Shift+Left", "Ctrl+Alt+Shift+Left"], tr!("Move pane left"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the active pane right in the split layout
            b("move-pane-right", &["Alt+Shift+Right", "Ctrl+Alt+Shift+Right"], tr!("Move pane right"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the active pane up in the split layout
            b("move-pane-up", &["Alt+Shift+Up", "Ctrl+Alt+Shift+Up"], tr!("Move pane up"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the active pane down in the split layout
            b("move-pane-down", &["Alt+Shift+Down", "Ctrl+Alt+Shift+Down"], tr!("Move pane down"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens a second pane to the right.
            b("split-right", &["Alt+V", "Ctrl+Alt+V", "Ctrl+Shift+V"], tr!("Split right"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens a second pane below.
            b("split-down", &["Alt+S", "Ctrl+Alt+S", "Ctrl+Shift+H"], tr!("Split down"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It flips the active split between side-by-side and stacked top/bottom.
            b("toggle-split", &["Alt+F", "Ctrl+Alt+F"], tr!("Flip split"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It closes the active pane.
            b("close-pane", &["Alt+X", "Ctrl+Alt+X", "Ctrl+Shift+W"], tr!("Close pane"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It fills the window with the active pane, or restores the split.
            b("zoom", &["Alt+Z", "Ctrl+Alt+Z", "Ctrl+Shift+Z"], tr!("Zoom pane"), false, Always, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It makes every pane the same size.
            b("balance", &["Alt+=", "Ctrl+Alt+=", "Ctrl+Shift+="], tr!("Balance panes"), false, Always, false),
            // Slint's rich text cannot be selected: the chat as plain text.
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the open chat as plain text to select from with the mouse or Shift+arrows and copy with Ctrl+C; a message's own select icon shows just that message.
            b("select-text", &["V"], tr!("Select text"), false, Agent, false),
            // Conversation view (#702): W opens or folds the work of the
            // message the keyboard is on (or the latest turn's), as a click
            // on its wrench or a right-click does; C shows the chat the
            // other way, as its own choice.
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens or folds the work of a finished turn in Conversation view (the message the keyboard is on, else the latest turn), or the running turn's Running box.
            b("show-work", &["W"], tr!("Show work"), false, Agent, false),
            // i18n: Keys (key context “Chat”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the open chat the other way: Conversation (your messages, the replies, cards; the work behind Show work) or Session (everything as it ran). On a Host that offers it.
            b("chat-view", &["C"], tr!("Conversation / Session"), false, Agent, false),
        ],
        "sidebar" => vec![
            // i18n: Keys (key context “Explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the cursor to the next chat in the explorer
            b("agent-next", &["J", "Down"], tr!("Next"), false, Rows, false),
            // i18n: Keys (key context “Explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the cursor to the chat above in the explorer
            b("agent-previous", &["K", "Up"], tr!("Previous"), false, Rows, false),
            // i18n: Keys (key context “Explorer”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It opens the chat under the cursor
            b("agent-open", &["Return", "Enter"], tr!("verb" => "Open"), false, Rows, false),
            // i18n: Keys (key context “Explorer”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It puts the keyboard in the explorer's search field
            b("agent-search", &["/"], tr!("verb" => "Search"), true, Always, false),
            // i18n: Keys (key context “Explorer”): the name of a key's action (noun), in the shortcut bar, Keys help (?) and the key-binding editor. It turns the explorer live preview on or off
            b("toggle-preview", &["P"], tr!("keys" => "Preview"), true, Always, false),
            // i18n: Keys (key context “Explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It switches the explorer to its compact view and back
            b("toggle-compact", &["V"], tr!("Compact view"), true, Always, false),
            // The cursor's chat: snoozed until its next message, or woken.
            // i18n: Keys (key context “Explorer”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It snoozes the chat until its next message, or wakes it when snoozed.
            b("snooze-toggle", &["S"], tr!("verb" => "Snooze"), true, Rows, false),
            // The row's own badge, by key (P is the preview).
            // i18n: Keys (key context “Explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the selected agent's background jobs and running helpers: open a job's output, stop a job or a helper. On Updates, every job.
            b("agent-processes", &["Shift+P", "Ctrl+Shift+P"], tr!("Processes"), false, Agent, false).hinted_while(Work),
            // i18n: Keys (key context “Explorer”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It folds a chat's sub-agents in the explorer
            b("fold", &["Left"], tr!("verb" => "Fold"), true, Folds, false),
            // i18n: Keys (key context “Explorer”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It unfolds a chat's sub-agents in the explorer
            b("unfold", &["L", "Right"], tr!("verb" => "Unfold"), true, Folds, false),
            // The explorer's header buttons, shown while it has the keyboard.
            // i18n: Keys (key context “Explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the hub to start a new agent.
            b("new", &["Ctrl+N"], tr!("New agent"), true, Always, false),
            // i18n: Keys (key context “Explorer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows or hides the explorer (sidebar)
            b("sidebar", &["Ctrl+B"], tr!("Hide sidebar"), true, Always, false),
        ],
        "composer" => vec![
            // i18n: Keys (key context “Composer”): the name of a key's action (noun), in the shortcut bar, Keys help (?) and the key-binding editor. It scrolls the chat to its newest message.
            b("jump-latest", &["Ctrl+End"], tr!("keys" => "Latest"), true, Behind, true),
            // i18n: Keys (key context “Composer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It sends the message
            b("send", &["Return"], tr!("Send"), false, Send, true),
            // i18n: Keys (key context “Composer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It starts a new line in the message
            b("newline", &["Shift+Return"], tr!("New line"), false, Always, true),
            // i18n: Keys (key context “Composer”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It queues the message to send after the running turn
            b("queue", &["Ctrl+Return"], tr!("verb" => "Queue"), true, Busy, true),
            // i18n: Keys (key context “Composer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It puts the keyboard on the chat
            b("focus-pane", &["Ctrl+H"], tr!("Chat"), false, Always, false),
            // i18n: Keys (key context “Composer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It puts the keyboard on the explorer (the list of chats)
            b("focus-sidebar", &["Ctrl+E"], tr!("Explorer"), false, Always, false),
            // The composer has no buttons: its actions are keys, shown here.
            // i18n: Keys (key context “Composer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It attaches a file to the message
            b("attach", &["Ctrl+Shift+O"], tr!("Attach"), true, Agent, true),
            // i18n: Keys (key context “Composer”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It interrupts what the open agent is doing.
            b("stop-agent", &["Ctrl+."], tr!("verb" => "Stop"), true, Busy, false),
            // i18n: Keys (key context “Composer”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It stops the voice reply that is playing
            b("silence", &["Ctrl+Shift+M"], tr!("Stop voice"), true, Playing, false),
        ],
        "search" => vec![
            // i18n: Keys (key context “Explorer search”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard from the search field to the results
            b("search-next", &["Down"], tr!("Results"), false, Rows, true),
            // i18n: Keys (key context “Explorer search”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
            b("escape", &["Escape"], tr!("Explorer"), false, Always, false),
        ],
        "settings" => vec![
            // i18n: Keys (key context “Settings”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It moves between settings
            b("settings-move", &["Up", "Down"], tr!("verb" => "Move"), true, Always, true),
            // i18n: Keys (key context “Settings”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It changes the setting under the cursor
            b("settings-open", &["Return"], tr!("verb" => "Change"), true, Always, true),
            // i18n: Keys (key context “Settings”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It searches the settings
            b("settings-search", &["/"], tr!("verb" => "Search"), true, Always, false),
            // i18n: Keys (key context “Settings”): the name of a key's action (noun), in the shortcut bar, Keys help (?) and the key-binding editor. It puts the setting under the cursor back to its default
            b("settings-reset", &["Delete"], tr!("keys" => "Default"), true, Always, false),
            // i18n: Keys (key context “Settings”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
            b("escape", &["Escape"], tr!("verb" => "Back"), true, Always, false),
            // i18n: Keys (key context “Settings”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the keys that matter where the keyboard is, your own bindings included.
            b("help-keys", &["?"], tr!("Keys"), true, Always, false),
        ],
        // The settings page's search field.
        "settings-search" => vec![
            // i18n: Keys (key context “Settings search”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves the keyboard from the settings search to the results
            b("settings-results", &["Down", "Return"], tr!("Results"), true, Always, false),
            // i18n: Keys (key context “Settings search”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It empties the settings search
            b("settings-search-cancel", &["Escape"], tr!("verb" => "Clear"), true, Always, false),
        ],
        "updates" => vec![
            // i18n: Keys (key context “Updates”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It loads the open chat again from the Host.
            b("refresh", &["F5"], tr!("verb" => "Refresh"), true, Always, false),
            // Every job, with its output and a stop.
            // i18n: Keys (key context “Updates”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the selected agent's background jobs and running helpers: open a job's output, stop a job or a helper. On Updates, every job.
            b("agent-processes", &["Ctrl+Shift+P"], tr!("Jobs"), true, Always, false),
            // i18n: Keys (key context “Updates”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
            b("escape", &["Escape"], tr!("Chats"), true, Always, false),
            // i18n: Keys (key context “Updates”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the keys that matter where the keyboard is, your own bindings included.
            b("help-keys", &["?"], tr!("Keys"), true, Always, false),
        ],
        "artifacts" => vec![
            // i18n: Keys (key context “Artifacts”): refreshes the global artifacts library from the Host
            b("refresh", &["F5"], tr!("verb" => "Refresh"), true, Always, false),
            // i18n: Keys (key context “Artifacts”): leaves the artifacts library back to chats
            b("escape", &["Escape"], tr!("Chats"), true, Always, false),
            // i18n: Keys (key context “Artifacts”): shows the keyboard shortcut help
            b("help-keys", &["?"], tr!("Keys"), true, Always, false),
        ],
        "artifacts-search" => vec![
            // i18n: Keys (key context “Artifacts search”): leaves search back to chats
            b("escape", &["Escape"], tr!("Chats"), true, Always, false),
        ],
        "teams" => vec![
            // i18n: Keys (key context “Teams”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
            b("escape", &["Escape"], tr!("Chats"), true, Always, false),
            // i18n: Keys (key context “Teams”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It shows the keys that matter where the keyboard is, your own bindings included.
            b("help-keys", &["?"], tr!("Keys"), true, Always, false),
        ],
        "intentions" => vec![
            // i18n: Intentions keyboard shortcuts, F5 action for reloading the intentions list
            b("refresh", &["F5"], tr!("verb" => "Refresh"), true, Always, false),
            // i18n: Intentions keyboard shortcuts, Escape action returning to conversations
            b("escape", &["Escape"], tr!("Chats"), true, Always, false),
            // i18n: Intentions keyboard shortcuts, help action showing available shortcuts
            b("help-keys", &["?"], tr!("Keys"), true, Always, false),
        ],
        "intentions-search" => vec![
            // i18n: Intentions keyboard shortcuts, Escape action for returning to conversations from the search field
            b("escape", &["Escape"], tr!("Chats"), true, Always, false),
        ],
        "dashboards" => vec![
            // i18n: Dashboard keyboard shortcuts, F5 action for refreshing dashboards
            b("refresh", &["F5"], tr!("verb" => "Refresh"), true, Always, false),
            // i18n: Dashboard keyboard shortcuts, Escape action returning to conversations
            b("escape", &["Escape"], tr!("Chats"), true, Always, false),
            // i18n: Dashboard keyboard shortcuts, help action showing available shortcuts
            b("help-keys", &["?"], tr!("Keys"), true, Always, false),
        ],
        "organization" => vec![
            // i18n: Organization keyboard shortcuts, F5 action for refreshing the current organization view
            b("refresh", &["F5"], tr!("verb" => "Refresh"), true, Always, false),
            // i18n: Organization keyboard shortcuts, Escape action returning to conversations
            b("escape", &["Escape"], tr!("Chats"), true, Always, false),
            // i18n: Organization keyboard shortcuts, help action showing available shortcuts
            b("help-keys", &["?"], tr!("Keys"), true, Always, false),
        ],
        "launch" => vec![
            // i18n: Keys (key context “New agent hub”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It opens the command palette
            b("switcher", &["Ctrl+K"], tr!("Commands"), true, Always, false),
            // The hub's own keys (it handles them; listed here for the bar).
            // i18n: Keys (key context “New agent hub”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It new agent hub: picks the backend (Claude, Codex, ...)
            b("launch-provider", &["Ctrl+Left"], tr!("Backend"), true, Always, true),
            // i18n: Keys (key context “New agent hub”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It new agent hub: picks the model
            b("launch-model", &["Ctrl+M"], tr!("Model"), true, Always, true),
            // i18n: Keys (key context “New agent hub”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It new agent hub: picks the reasoning effort
            b("launch-effort", &["Ctrl+E"], tr!("Effort"), true, Always, true),
            // i18n: Keys (key context “New agent hub”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It new agent hub: picks the folder the agent works in
            b("launch-directory", &["Ctrl+D"], tr!("Directory"), true, Always, true),
            // i18n: Keys (key context “New agent hub”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It new agent hub: creates a new contact
            b("launch-new-contact", &["Ctrl+N"], tr!("New contact"), true, Always, true),
            // i18n: Keys (key context “New agent hub”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It new agent hub: shows every option
            b("launch-show-all", &["Ctrl+T"], tr!("Show all"), true, Always, true),
            // i18n: Keys (key context “New agent hub”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It starts a new chat in another folder.
            b("change-directory", &["Ctrl+Alt+D"], tr!("Change directory"), false, Always, false),
            // i18n: Keys (key context “New agent hub”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
            b("escape", &["Escape"], tr!("verb" => "Back"), true, Always, false),
        ],
        // i18n: Keys (key context “Dialogs”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
        "modal" => vec![b("escape", &["Escape"], tr!("verb" => "Close"), true, Always, false)],
        // The agent profile's Backend picker (#720): keys move, pick and step back.
        "transit" => vec![
            // i18n: Keys (key context “Backend picker”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves to the next backend in the picker
            b("transit-down", &["Down", "J"], tr!("Next"), true, Always, false),
            // i18n: Keys (key context “Backend picker”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves to the backend above in the picker
            b("transit-up", &["Up", "K"], tr!("Previous"), true, Always, false),
            // i18n: Keys (key context “Backend picker”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It chooses the backend under the cursor
            b("transit-enter", &["Return"], tr!("Choose"), true, Always, false),
            // i18n: Keys (key context “Backend picker”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It leaves where the keyboard is, back to the place this label names
            b("escape", &["Escape"], tr!("verb" => "Back"), true, Always, false),
        ],
        // The agent profile from the keyboard: a cursor walks its rows, Tab its
        // cards; a digit jumps to a section (the cards' titles show which);
        // Enter acts on the row, Left and Right change a choice.
        "profile" => vec![
            // i18n: Keys (key context “Agent profile”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It jumps to a section of the agent profile by its number
            b("profile-section", &["1", "2", "3", "4", "5", "6", "7", "8", "9"], tr!("Sections"), true, Always, false),
            // i18n: Keys (key context “Agent profile”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves to the next row of the agent profile
            b("profile-down", &["Down", "J"], tr!("Next"), false, Always, false),
            // i18n: Keys (key context “Agent profile”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves to the row above in the agent profile
            b("profile-up", &["Up", "K"], tr!("Previous"), false, Always, false),
            // i18n: Keys (key context “Agent profile”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves to the next card of the agent profile
            b("profile-next-card", &["Tab"], tr!("Next card"), false, Always, false),
            // i18n: Keys (key context “Agent profile”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It moves to the card before in the agent profile
            b("profile-previous-card", &["Shift+Tab"], tr!("Previous card"), false, Always, false),
            // i18n: Keys (key context “Agent profile”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It acts on the row of the agent profile (opens it)
            b("profile-enter", &["Return"], tr!("verb" => "Open"), true, Always, false),
            // i18n: Keys (key context “Agent profile”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It changes the choice on the row
            b("profile-left", &["Left"], tr!("verb" => "Change"), false, Always, false),
            // i18n: Keys (key context “Agent profile”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It changes the choice on the row
            b("profile-right", &["Right"], tr!("verb" => "Change"), false, Always, false),
        ],
        // Link hints show: digits pick a link (the bar says which), Enter
        // opens a number that also starts a longer one; any other key
        // cancels.
        "hints" => vec![
            // i18n: Keys (key context “Link numbers”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It opens the link with the typed number
            b("hint-digit", &["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"], tr!("verb" => "Open"), true, Always, false),
            // i18n: Keys (key context “Link numbers”): the name of a key's action (verb, an action), in the shortcut bar, Keys help (?) and the key-binding editor. It opens the link with the number typed so far
            b("hint-open", &["Return"], tr!("verb" => "Open"), false, Always, false),
            // i18n: Keys (key context “Link numbers”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It removes the last digit typed while link numbers show
            b("hint-back", &["Backspace"], tr!("Undo digit"), false, Always, false),
            // i18n: Keys (key context “Link numbers”): the name of a key's action, in the shortcut bar, Keys help (?) and the key-binding editor. It hides the link numbers
            b("hint-cancel", &["Escape"], tr!("Cancel"), true, Always, false),
        ],
        _ => Vec::new(),
    }
}

pub const STATES: &[&str] = &["root", "main", "workspace", "navigation", "pane", "sidebar", "composer", "search", "settings", "settings-search", "updates", "artifacts", "artifacts-search", "teams", "intentions", "intentions-search", "dashboards", "organization", "launch", "modal", "profile", "transit", "blocked", "hints"];

/// What the guards test.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Facts {
    pub attention: bool,
    pub agent: bool,
    pub rows: bool,
    pub can_send: bool,
    pub busy: bool,
    pub playing: bool,
    pub behind: bool,
    pub folds: bool,
    pub artifacts: bool,
    pub artifact: bool,
    pub layout_warning: bool,
    pub work: bool,
    pub queued: bool,
}

impl Facts {
    pub(super) fn allows(self, guard: Guard) -> bool {
        match guard {
            Guard::None => true,
            Guard::Attention => self.attention,
            Guard::Agent => self.agent,
            Guard::Rows => self.rows,
            Guard::Send => self.can_send,
            Guard::Busy => self.busy,
            Guard::Playing => self.playing,
            Guard::Behind => self.behind,
            Guard::Folds => self.folds,
            Guard::Artifacts => self.artifacts,
            Guard::Artifact => self.artifact,
            Guard::LayoutWarning => self.layout_warning,
            Guard::Work => self.work,
            Guard::Queued => self.queued,
        }
    }
}

/// The contexts a user binds keys in, outermost first, with their names.
/// "Everywhere" is the window's surfaces, not its dialogs.
pub const CONTEXTS: &[(&str, &str)] = &[
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): everywhere in the window (its surfaces, not dialogs)
    ("main", crate::en::tr!("Everywhere")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the chats surface (chat, composer, explorer)
    ("workspace", crate::en::tr!("Chats")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the chat and the explorer, not while typing
    ("navigation", crate::en::tr!("Chat and explorer")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the chat pane
    ("pane", crate::en::tr!("Chat")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the explorer, the list of chats
    ("sidebar", crate::en::tr!("Explorer")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the message field
    ("composer", crate::en::tr!("Composer")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the explorer's search field
    ("search", crate::en::tr!("Explorer search")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the settings page
    ("settings", crate::en::tr!("Settings")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the settings page's search field
    ("settings-search", crate::en::tr!("Settings search")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the updates feed
    ("updates", crate::en::tr!("Updates")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the global artifacts library across all agents
    ("artifacts", crate::en::tr!("Artifacts")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the global artifacts library search field
    ("artifacts-search", crate::en::tr!("Artifacts search")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the teams page
    ("teams", crate::en::tr!("Teams")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): tracked user intentions
    ("intentions", crate::en::tr!("Intentions")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): intentions search field
    ("intentions-search", crate::en::tr!("Intentions search")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): custom Host dashboards
    ("dashboards", crate::en::tr!("Dashboards")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): self-hosted organization workspace
    ("organization", crate::en::tr!("Organization")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the hub that starts a new agent
    ("launch", crate::en::tr!("New agent hub")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): an agent's profile
    ("profile", crate::en::tr!("Agent profile")),
    // i18n: Key-binding editor and Keys help, the name of a key context (where a key works): the agent profile's backend picker
    ("transit", crate::en::tr!("Backend picker")),
];

/// A context's name in the app's language.
pub fn context_name(state: &str) -> String {
    CONTEXTS.iter().find(|(s, _)| *s == state).map_or_else(|| state.to_owned(), |(_, name)| crate::local(name))
}

/// Text fields, where a key without Ctrl or Alt types.
pub(super) const TYPING: &[&str] = &["composer", "search", "settings-search", "intentions-search", "artifacts-search"];
