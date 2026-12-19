//! Page registry.
//!
//! Every tool is one page: a GPUI view in its own module under `pages/`.
//! [`PAGES`] lists them in sidebar order with their title, group, icon and
//! constructor. The shell builds a page the first time it is shown and keeps
//! it alive afterwards, so a page keeps its state while the user switches
//! away and back.
//!
//! Adding a page:
//!
//! 1. write `pages/my_tool.rs` with a view and
//!    `pub fn build(id: PageId, window: &mut Window, cx: &mut App) -> AnyView`,
//!    and declare it here with `pub mod my_tool;`;
//! 2. point its entry in [`PAGES`] at `my_tool::build` (most tools already
//!    have a `PageId` variant and a placeholder entry; a new tool adds both).
//!
//! The sidebar, the command palette and the screenshot harness all read
//! [`PAGES`], so the page shows up in each of them without other changes.
//!
//! Pages talk to the core only through [`crate::state::AppState`].

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod automation_shots;
pub mod comparer;
pub mod dashboard;
pub mod decoder;
pub mod environment;
pub mod files;
pub mod findings;
pub mod history;
pub mod intercept;
pub mod jwt;
pub mod logger;
pub mod match_replace;
pub mod organizer;
#[path = "../state/scanner.rs"]
pub(crate) mod passive;
pub mod placeholder;
pub mod plugins;
pub mod projects;
pub mod proxy;
pub mod replay;
pub mod reports;
#[path = "../state/findings.rs"]
pub(crate) mod results;
pub mod scanner;
pub mod scope;
pub mod scripts;
pub mod search;
pub mod settings;
pub mod sitemap;
pub mod websockets;
pub mod workflows;

use gpui_kit::assets::IconName;
use gpui_kit::{AnyView, App, Window};

/// Every page of the shell.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageId {
    Dashboard,
    Projects,
    Proxy,
    Intercept,
    History,
    WebSockets,
    MatchReplace,
    Logger,
    Replay,
    Automate,
    Scope,
    Sitemap,
    Organizer,
    Search,
    Scanner,
    Discovery,
    Authorization,
    Findings,
    Reports,
    Decoder,
    Comparer,
    Sequencer,
    Jwt,
    Oast,
    Workflows,
    Scripts,
    Plugins,
    Environment,
    Files,
    Settings,
}

/// Sidebar section of a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageGroup {
    Overview,
    Proxy,
    Testing,
    Target,
    Scanning,
    Results,
    Utilities,
    Automation,
    Workspace,
}

impl PageGroup {
    pub const ALL: [PageGroup; 9] = [
        PageGroup::Overview,
        PageGroup::Proxy,
        PageGroup::Testing,
        PageGroup::Target,
        PageGroup::Scanning,
        PageGroup::Results,
        PageGroup::Utilities,
        PageGroup::Automation,
        PageGroup::Workspace,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Proxy => "Proxy",
            Self::Testing => "Testing",
            Self::Target => "Target",
            Self::Scanning => "Discovery & Scanning",
            Self::Results => "Results",
            Self::Utilities => "Utilities",
            Self::Automation => "Automation",
            Self::Workspace => "Workspace",
        }
    }
}

/// Constructs a page's view.
pub type PageBuilder = fn(PageId, &mut Window, &mut App) -> AnyView;

/// Static description of a page.
pub struct PageMeta {
    pub id: PageId,
    pub title: &'static str,
    pub group: PageGroup,
    pub icon: IconName,
    /// One line shown under the title and in the command palette.
    pub summary: &'static str,
    /// Features a placeholder page announces.
    pub upcoming: &'static [&'static str],
    pub build: PageBuilder,
}

macro_rules! page {
    ($id:ident, $title:literal, $group:ident, $icon:ident, $summary:literal, $build:path) => {
        page!($id, $title, $group, $icon, $summary, $build, [])
    };
    ($id:ident, $title:literal, $group:ident, $icon:ident, $summary:literal, $build:path, [$($up:literal),* $(,)?]) => {
        PageMeta {
            id: PageId::$id,
            title: $title,
            group: PageGroup::$group,
            icon: IconName::$icon,
            summary: $summary,
            upcoming: &[$($up),*],
            build: $build,
        }
    };
}

/// The registry, in sidebar order.
pub static PAGES: &[PageMeta] = &[
    page!(
        Dashboard,
        "Overview",
        Overview,
        LayoutDashboard,
        "Project, proxy and quick start at a glance",
        dashboard::build
    ),
    page!(
        Projects,
        "Projects",
        Overview,
        FolderKanban,
        "Create, open, back up and restore projects",
        projects::build
    ),
    page!(
        Proxy,
        "Proxy",
        Proxy,
        Server,
        "Listeners, TLS, upstream proxy, DNS and the project CA",
        proxy::build
    ),
    page!(
        Intercept,
        "Intercept",
        Proxy,
        Hand,
        "Pause, edit, forward or drop requests and responses",
        intercept::build,
        [
            "Hold requests and responses in a queue",
            "Edit, forward or drop each message",
            "WebSocket message interception",
            "Original vs modified view"
        ]
    ),
    page!(
        History,
        "HTTP History",
        Proxy,
        Clock,
        "Every captured request and response",
        history::build
    ),
    page!(
        WebSockets,
        "WebSocket History",
        Proxy,
        Cable,
        "Captured WebSocket connections and messages",
        websockets::build,
        [
            "Connections and frames per message",
            "Text, binary and close frames",
            "Send frames to WebSocket replay"
        ]
    ),
    page!(
        MatchReplace,
        "Match & Replace",
        Proxy,
        Replace,
        "Rewrite traffic with text, regex or script rules",
        match_replace::build,
        [
            "Request, response and WebSocket rules",
            "Literal, regex and script matchers",
            "Per-rule hit counters"
        ]
    ),
    page!(
        Logger,
        "Logger",
        Proxy,
        ScrollText,
        "Traffic from every tool, including plugins",
        logger::build
    ),
    page!(
        Replay,
        "Replay",
        Testing,
        Repeat,
        "Edit and resend requests, keeping a send history",
        replay::build
    ),
    page!(
        Automate,
        "Automate",
        Testing,
        Zap,
        "Fuzz requests with payloads at marked positions",
        placeholder::build,
        [
            "Sniper, battering ram, pitchfork and cluster bomb",
            "Payload generators and processors",
            "Result extractors and rate control"
        ]
    ),
    page!(
        Scope,
        "Scope",
        Target,
        Crosshair,
        "Hosts and URLs in or out of the test",
        scope::build
    ),
    page!(
        Organizer,
        "Organizer",
        Target,
        FolderOpen,
        "Collections of exchanges with notes",
        organizer::build
    ),
    page!(
        Sitemap,
        "Sitemap",
        Target,
        Network,
        "Discovered hosts, folders and endpoints as a tree",
        sitemap::build
    ),
    page!(
        Search,
        "Search",
        Target,
        Search,
        "Search all project traffic by text or regex",
        search::build
    ),
    page!(
        Scanner,
        "Scanner",
        Scanning,
        ScanSearch,
        "Review captured traffic with passive checks",
        scanner::build
    ),
    page!(
        Discovery,
        "Crawler & Discovery",
        Scanning,
        Radar,
        "Crawl, discover content and parameters",
        placeholder::build,
        [
            "Crawler",
            "Content and parameter discovery",
            "API imports: OpenAPI, Postman, WSDL"
        ]
    ),
    page!(
        Authorization,
        "Authorization",
        Scanning,
        ShieldCheck,
        "Repeat requests as other users to find access-control flaws",
        placeholder::build,
        [
            "Authorization matrix by role",
            "Session switcher and session rules",
            "Macros"
        ]
    ),
    page!(
        Findings,
        "Findings",
        Results,
        Bug,
        "Review evidence and triage project findings",
        findings::build
    ),
    page!(
        Reports,
        "Reports",
        Results,
        FileText,
        "Preview and export project findings",
        reports::build
    ),
    page!(
        Decoder,
        "Decoder",
        Utilities,
        Binary,
        "Encode, decode and hash in layers",
        decoder::build
    ),
    page!(
        Comparer,
        "Comparer",
        Utilities,
        GitCompare,
        "Differences between requests, responses or text",
        comparer::build
    ),
    page!(
        Sequencer,
        "Sequencer",
        Utilities,
        Dices,
        "Randomness analysis of tokens",
        placeholder::build,
        ["Live and manual token capture", "Entropy and FIPS tests"]
    ),
    page!(
        Jwt,
        "JWT Inspector",
        Utilities,
        KeyRound,
        "Inspect claims and verify a local signature",
        jwt::build
    ),
    page!(
        Oast,
        "OAST",
        Utilities,
        Satellite,
        "Out-of-band DNS, HTTP and SMTP interactions",
        placeholder::build,
        ["Unique payload domains", "Interaction log"]
    ),
    page!(
        Workflows,
        "Workflows",
        Automation,
        Workflow,
        "Visual node graphs run by hand or on new traffic",
        workflows::build
    ),
    page!(
        Scripts,
        "Scripts",
        Automation,
        FileCode,
        "Scripts that filter, transform and analyze traffic",
        scripts::build
    ),
    page!(
        Plugins,
        "Plugins",
        Automation,
        Puzzle,
        "Install and manage plugins and the local catalog",
        plugins::build
    ),
    page!(
        Environment,
        "Environment",
        Workspace,
        Variable,
        "Variables for tokens, IDs and other values",
        environment::build
    ),
    page!(
        Files,
        "Files",
        Workspace,
        FolderOpen,
        "Wordlists and other files used in tests",
        files::build
    ),
    page!(
        Settings,
        "Settings",
        Workspace,
        Settings,
        "Appearance and about",
        settings::build
    ),
];

impl PageId {
    pub fn meta(self) -> &'static PageMeta {
        PAGES
            .iter()
            .find(|meta| meta.id == self)
            .expect("every page is registered")
    }

    /// Stable lowercase name used for screenshot files and test lookups.
    pub fn slug(self) -> String {
        self.meta()
            .title
            .to_ascii_lowercase()
            .replace(" & ", "-")
            .replace([' ', '&'], "-")
    }

    pub fn all() -> impl Iterator<Item = PageId> {
        PAGES.iter().map(|meta| meta.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_is_registered_once_with_a_unique_slug() {
        let mut ids: Vec<_> = PageId::all().collect();
        let count = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), count);
        let mut slugs: Vec<_> = PageId::all().map(PageId::slug).collect();
        slugs.sort();
        slugs.dedup();
        assert_eq!(slugs.len(), count);
        assert_eq!(PageId::MatchReplace.slug(), "match-replace");
        assert_eq!(PageId::History.slug(), "http-history");
    }
}
