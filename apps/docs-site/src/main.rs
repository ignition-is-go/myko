use leptos::mount::mount_to_body;
use leptos::prelude::*;

const SOURCE_REVISION: &str = env!("MYKO_SOURCE_REVISION");
const SOURCE_BRANCH: &str = env!("MYKO_SOURCE_BRANCH");
const SOURCE_STATE: &str = env!("MYKO_SOURCE_STATE");
const REPOSITORY: &str = "https://github.com/ignition-is-go/myko";

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlowKind {
    Command,
    State,
    Replication,
}

#[derive(Clone, Copy)]
struct FlowStep {
    number: &'static str,
    title: &'static str,
    owner: &'static str,
    detail: &'static str,
}

const COMMAND_STEPS: &[FlowStep] = &[
    FlowStep {
        number: "01",
        title: "Declare intent",
        owner: "application",
        detail: "A typed command body names its service, output, and optional item boundary at compile time.",
    },
    FlowStep {
        number: "02",
        title: "Address the work",
        owner: "client edge",
        detail: "The app supplies a stable command ID, target scope, and authenticated principal context.",
    },
    FlowStep {
        number: "03",
        title: "Persist admission",
        owner: "authoritative node",
        detail: "Submission enters immutable history before execution. Conflicting reuse of an ID is rejected.",
    },
    FlowStep {
        number: "04",
        title: "Run once locally",
        owner: "application node",
        detail: "Only the origin node claims executable work. Replicated submissions remain observable projections.",
    },
    FlowStep {
        number: "05",
        title: "Commit one batch",
        owner: "command context",
        detail: "Typed mutations and the result commit atomically, or the command is rejected, retried, or cancelled.",
    },
    FlowStep {
        number: "06",
        title: "Wake the graph",
        owner: "reactive runtime",
        detail: "Item projections update at one log position; dependent queries, reports, views, and UI cells react.",
    },
];

const STATE_STEPS: &[FlowStep] = &[
    FlowStep {
        number: "01",
        title: "Replay facts",
        owner: "event journal",
        detail: "Accepted command lifecycle events and atomic mutation batches are the durable source of truth.",
    },
    FlowStep {
        number: "02",
        title: "Materialize items",
        owner: "federation node",
        detail: "The node reconstructs current typed items by source, service, scope, type, and stable ID.",
    },
    FlowStep {
        number: "03",
        title: "Run typed queries",
        owner: "myko-items",
        detail: "ItemQuery receives a typed projection, never raw envelopes or transport cursors.",
    },
    FlowStep {
        number: "04",
        title: "Compose dependencies",
        owner: "myko + Hyphae",
        detail: "Registered queries feed application reports and views through a retained reactive graph.",
    },
    FlowStep {
        number: "05",
        title: "Snapshot, then follow",
        owner: "session boundary",
        detail: "A fixed log ceiling and a follow cursor form one gap-free current-then-live stream.",
    },
    FlowStep {
        number: "06",
        title: "Render coherent state",
        owner: "UI adapter",
        detail: "Leptos, Ratatui, or another adapter bridges the same cell; it does not create a second state store.",
    },
];

const REPLICATION_STEPS: &[FlowStep] = &[
    FlowStep {
        number: "01",
        title: "Verify identity",
        owner: "Iroh endpoint",
        detail: "A native descriptor binds the authenticated Iroh endpoint to the expected Myko source log.",
    },
    FlowStep {
        number: "02",
        title: "Resume a source cursor",
        owner: "peer supervisor",
        detail: "Each followed source retains an independent durable checkpoint across reconnects and restarts.",
    },
    FlowStep {
        number: "03",
        title: "Pull immutable batches",
        owner: "myko-iroh",
        detail: "Followers request complete history or a scope-filtered subset strictly after their checkpoint.",
    },
    FlowStep {
        number: "04",
        title: "Ingest without executing",
        owner: "replica node",
        detail: "Remote facts preserve their origin. A replica materializes them but never claims foreign commands.",
    },
    FlowStep {
        number: "05",
        title: "Project remote state",
        owner: "typed state layer",
        detail: "Queries can select one authoritative source or compose state across sources explicitly.",
    },
    FlowStep {
        number: "06",
        title: "Advance after ingest",
        owner: "cursor store",
        detail: "The checkpoint moves only after a valid batch is accepted, preventing acknowledged history loss.",
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum BuildTab {
    Model,
    Command,
    Handler,
    Compose,
}

#[derive(Clone, Copy)]
struct BuildExample {
    eyebrow: &'static str,
    title: &'static str,
    detail: &'static str,
    source: &'static str,
    code: &'static str,
}

const MODEL_EXAMPLE: BuildExample = BuildExample {
    eyebrow: "1 / model",
    title: "Choose the atomicity boundary",
    detail: "The service catalog and item live in different Forrest modules. Together they declare the atomicity boundary and the item's scope.",
    source: "forrest-core/src/lib.rs + mailbox.rs",
    code: r"// forrest-core/src/lib.rs
#[myko_service(mailbox::AgentMessage)]
pub struct MessagingService;

// forrest-core/src/mailbox.rs
#[myko_item(
    service = crate::MessagingService,
    scoped_by = Agent
)]
pub struct AgentMessage {
    pub from: AgentId,
    pub to: AgentId,
    pub reply_to: Option<AgentMessageId>,
    pub blocks: Vec<ContentBlock>,
}",
};

const COMMAND_EXAMPLE: BuildExample = BuildExample {
    eyebrow: "2 / intent",
    title: "Declare a bounded operation",
    detail: "The macro generates the stable service and command identities, serialization contract, and typed output association.",
    source: "forrest-core/src/mailbox.rs",
    code: r"#[myko_command(DeliveryStatus, item = AgentMessage)]
pub struct SendAgentMessage {
    pub message: AgentMessage,
}",
};

const HANDLER_EXAMPLE: BuildExample = BuildExample {
    eyebrow: "3 / execute",
    title: "Enforce invariants, emit typed state",
    detail: "The handler sees a scoped capability. It cannot silently write an item owned by another service or commit outside the command scope.",
    source: "forrest-core/src/mailbox.rs",
    code: r"impl CommandHandler for SendAgentMessage {
    fn scope(&self, _node_id: NodeId) -> AgentId {
        self.message.to.clone()
    }

    fn execute(
        self,
        context: CommandContext<MessagingService, Agent>,
    ) -> Result<Self::Output, CommandError> {
        validate_message_envelope(
            &self.message,
            context.scope_id(),
            context.principal_id(),
        )
        .map_err(CommandError::reject)?;

        context.emit_set(&self.message)?;
        Ok(DeliveryStatus::Delivered)
    }
}",
};

const COMPOSE_EXAMPLE: BuildExample = BuildExample {
    eyebrow: "4 / compose",
    title: "Activate services once",
    detail: "Forrest explicitly activates its service catalog, then attaches that immutable application declaration to whichever Myko node substrate it opens.",
    source: "forrest-node/src/application.rs",
    code: r"pub fn myko_application() -> MykoApplication {
    MykoApplication::builder()
        .service::<HostingService>()
        .service::<AgentService>()
        .service::<MessagingService>()
        .service::<AccessService>()
        .build()
}

pub fn application_host(node: Node) -> Result<ApplicationHost, String> {
    ApplicationHost::new(node, myko_application())
}",
};

#[derive(Clone, Copy)]
struct CrateInfo {
    name: &'static str,
    layer: &'static str,
    summary: &'static str,
    path: &'static str,
}

const CRATES: &[CrateInfo] = &[
    CrateInfo {
        name: "myko-items",
        layer: "contract",
        summary: "Typed service, item, mutation, projection, and query contracts.",
        path: "libs/myko/items",
    },
    CrateInfo {
        name: "myko-items-macros",
        layer: "contract",
        summary: "Generates stable IDs and schemas for services, items, commands, and subtypes.",
        path: "libs/myko/items-macros",
    },
    CrateInfo {
        name: "myko",
        layer: "application",
        summary: "Service catalog, bounded handlers, resources, reactive queries, reports, and views.",
        path: "libs/myko/core",
    },
    CrateInfo {
        name: "myko-federation",
        layer: "semantic core",
        summary: "Transport-neutral nodes, command lifecycles, history, scopes, projections, and follows.",
        path: "libs/myko/federation",
    },
    CrateInfo {
        name: "myko-redb",
        layer: "durability",
        summary: "Crash-safe immutable event journal and durable replication checkpoints.",
        path: "libs/myko/redb",
    },
    CrateInfo {
        name: "myko-wire",
        layer: "boundary",
        summary: "Canonical, bounded, versioned request and frame envelopes.",
        path: "libs/myko/wire",
    },
    CrateInfo {
        name: "myko-session",
        layer: "boundary",
        summary: "Transport-neutral authorization, request routing, snapshots, and live stream lifecycle.",
        path: "libs/myko/session",
    },
    CrateInfo {
        name: "myko-iroh",
        layer: "native network",
        summary: "Authenticated commands, typed streams, pairing, and directional peer replication over Iroh.",
        path: "libs/myko/iroh",
    },
    CrateInfo {
        name: "myko-local",
        layer: "local edge",
        summary: "Owner-local Unix transport for apps that share a machine with a node.",
        path: "libs/myko/local",
    },
    CrateInfo {
        name: "myko-node",
        layer: "composition",
        summary: "Restartable Redb + Iroh runtime with stable identities and supervised peers.",
        path: "libs/myko/node",
    },
    CrateInfo {
        name: "myko-discovery",
        layer: "bootstrap",
        summary: "Bounded local-network discovery for native node descriptors.",
        path: "libs/myko/discovery",
    },
    CrateInfo {
        name: "myko-ratatui",
        layer: "UI lifecycle",
        summary: "Retains reactive cells and coalesces redraw wakeups without becoming a widget library.",
        path: "libs/myko/ratatui",
    },
];

const fn flow_steps(kind: FlowKind) -> &'static [FlowStep] {
    match kind {
        FlowKind::Command => COMMAND_STEPS,
        FlowKind::State => STATE_STEPS,
        FlowKind::Replication => REPLICATION_STEPS,
    }
}

const fn flow_note(kind: FlowKind) -> (&'static str, &'static str) {
    match kind {
        FlowKind::Command => (
            "The authority rule",
            "The node that admitted a command is the only node allowed to execute it. Replication distributes the outcome, not duplicate work.",
        ),
        FlowKind::State => (
            "The coherence rule",
            "A snapshot and its follow stream share one boundary. Consumers never patch a race between a point-in-time query and a later subscription.",
        ),
        FlowKind::Replication => (
            "The source rule",
            "Every replicated fact keeps its authoritative source identity. A serving node and a source node are different dimensions in the state model.",
        ),
    }
}

const fn build_example(tab: BuildTab) -> BuildExample {
    match tab {
        BuildTab::Model => MODEL_EXAMPLE,
        BuildTab::Command => COMMAND_EXAMPLE,
        BuildTab::Handler => HANDLER_EXAMPLE,
        BuildTab::Compose => COMPOSE_EXAMPLE,
    }
}

fn source_url(path: &str) -> String {
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str);
    let is_file = extension.is_some_and(|extension| {
        extension.eq_ignore_ascii_case("rs") || extension.eq_ignore_ascii_case("md")
    });
    let view = if is_file { "blob" } else { "tree" };
    format!("{REPOSITORY}/{view}/{SOURCE_REVISION}/{path}")
}

#[component]
fn Mark() -> impl IntoView {
    view! {
        <span class="mark" aria-hidden="true">
            <span class="mark-orbit"></span>
            <span class="mark-core"></span>
        </span>
    }
}

#[component]
fn ArrowIcon() -> impl IntoView {
    view! {
        <svg viewBox="0 0 18 18" aria-hidden="true">
            <path d="M3 9h11M10 5l4 4-4 4"></path>
        </svg>
    }
}

#[component]
fn MyceliumField() -> impl IntoView {
    view! {
        <svg class="mycelium-field" viewBox="0 0 900 700" aria-hidden="true">
            <g class="hyphae hyphae-primary">
                <path d="M-20 602C98 554 121 470 219 443S365 482 418 356 548 156 685 215 810 262 924 66"></path>
                <path d="M219 443C185 354 119 321 48 327"></path>
                <path d="M219 443C282 374 301 278 275 201"></path>
                <path d="M418 356C493 364 536 433 648 455S805 439 919 518"></path>
                <path d="M418 356C392 260 420 194 474 125S521 41 534-29"></path>
                <path d="M685 215C647 142 652 74 706 15"></path>
                <path d="M685 215C754 180 818 182 901 215"></path>
            </g>
            <g class="hyphae hyphae-secondary">
                <path d="M-18 655C118 639 169 568 262 574S405 650 493 560 614 433 747 514 851 612 925 606"></path>
                <path d="M262 574C317 516 327 442 315 383"></path>
                <path d="M493 560C536 615 544 665 539 720"></path>
                <path d="M747 514C758 441 804 382 893 353"></path>
                <path d="M48 327C51 235 97 168 181 124S269 46 263-18"></path>
                <path d="M275 201C337 166 377 113 387 45"></path>
            </g>
            <g class="spores">
                <circle cx="48" cy="327" r="4"></circle>
                <circle cx="181" cy="124" r="3"></circle>
                <circle cx="219" cy="443" r="6"></circle>
                <circle cx="275" cy="201" r="4"></circle>
                <circle cx="315" cy="383" r="3"></circle>
                <circle cx="418" cy="356" r="7"></circle>
                <circle cx="474" cy="125" r="4"></circle>
                <circle cx="493" cy="560" r="5"></circle>
                <circle cx="648" cy="455" r="4"></circle>
                <circle cx="685" cy="215" r="6"></circle>
                <circle cx="747" cy="514" r="4"></circle>
                <circle cx="893" cy="353" r="3"></circle>
            </g>
        </svg>
    }
}

#[component]
fn SourceBadge(path: &'static str) -> impl IntoView {
    let href = source_url(path);
    view! {
        <a class="source-badge" href=href target="_blank" rel="noreferrer">
            <span class="source-dot"></span>
            {path}
        </a>
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Today,
    Design,
}

#[derive(Clone, Copy)]
struct NavSection {
    id: &'static str,
    number: &'static str,
    label: &'static str,
}

const TODAY_SECTIONS: &[NavSection] = &[
    NavSection {
        id: "model",
        number: "01",
        label: "Working model",
    },
    NavSection {
        id: "runtime",
        number: "02",
        label: "Runtime traces",
    },
    NavSection {
        id: "build",
        number: "03",
        label: "Building an app",
    },
    NavSection {
        id: "federation",
        number: "04",
        label: "Nodes and transports",
    },
    NavSection {
        id: "crates",
        number: "05",
        label: "Crate atlas",
    },
];

const DESIGN_SECTIONS: &[NavSection] = &[
    NavSection {
        id: "start",
        number: "06",
        label: "Start here",
    },
    NavSection {
        id: "words",
        number: "07",
        label: "Vocabulary",
    },
    NavSection {
        id: "design",
        number: "08",
        label: "Federation design",
    },
    NavSection {
        id: "rules",
        number: "09",
        label: "Rule status",
    },
    NavSection {
        id: "partitions",
        number: "10",
        label: "Partitions (Myko 7)",
    },
    NavSection {
        id: "meet",
        number: "11",
        label: "Where they meet",
    },
    NavSection {
        id: "scopemap",
        number: "12",
        label: "Scope model: today",
    },
    NavSection {
        id: "scopes",
        number: "13",
        label: "Scope model: rethink",
    },
    NavSection {
        id: "crate-map",
        number: "14",
        label: "Crate map",
    },
    NavSection {
        id: "state",
        number: "15",
        label: "Branch state",
    },
];

// NOTE(ts): anchors inside the guide markup that are not top-level sections but are linked to.
const DESIGN_SUB_ANCHORS: &[&str] = &[
    "fed-roles",
    "fed-saving",
    "fed-work",
    "fed-return",
    "fed-ownership",
];

const RULE_FILTER_IDS: [&str; 4] = ["f-all", "f-ok", "f-mid", "f-no"];

const GUIDE_HTML: &str = include_str!("../content/guide.html");

const fn view_sections(view: View) -> &'static [NavSection] {
    match view {
        View::Today => TODAY_SECTIONS,
        View::Design => DESIGN_SECTIONS,
    }
}

fn view_for_anchor(anchor: &str) -> View {
    let in_design = DESIGN_SECTIONS.iter().any(|section| section.id == anchor)
        || DESIGN_SUB_ANCHORS.contains(&anchor)
        || anchor == "guide";
    if in_design { View::Design } else { View::Today }
}

fn current_anchor() -> String {
    window()
        .location()
        .hash()
        .unwrap_or_default()
        .trim_start_matches('#')
        .to_owned()
}

// NOTE(ts): both views stay mounted and the inactive one is `hidden`, so the browser's own
// anchor jump can miss a section that was hidden when the hash changed; scroll after it shows.
fn scroll_to_anchor(anchor: String) {
    // NOTE(ts): two frames, so the view switch has rendered before the browser measures the target.
    request_animation_frame(move || {
        request_animation_frame(move || {
            let target = if anchor.is_empty() || anchor == "guide" {
                "top".to_owned()
            } else {
                anchor
            };
            if let Some(element) = document().get_element_by_id(&target) {
                element.scroll_into_view();
            }
        });
    });
}

fn apply_rule_filter(event: &leptos::ev::MouseEvent) {
    use leptos::wasm_bindgen::JsCast;
    let Some(button) = event
        .target()
        .and_then(|target| target.dyn_into::<leptos::web_sys::Element>().ok())
        .and_then(|element| element.closest("[data-f]").ok().flatten())
    else {
        return;
    };
    let Some(filter) = button.get_attribute("data-f") else {
        return;
    };
    let Some(board) = document().get_element_by_id("rules") else {
        return;
    };
    let _ = board.set_attribute("data-filter", &filter);
    for id in RULE_FILTER_IDS {
        if let Some(other) = document().get_element_by_id(id) {
            let pressed = other.get_attribute("data-f").as_deref() == Some(filter.as_str());
            let _ = other.set_attribute("aria-pressed", if pressed { "true" } else { "false" });
        }
    }
}

fn reveal_current_chip() {
    let document = document();
    let (Ok(Some(strip)), Ok(Some(chip))) = (
        document.query_selector(".section-strip-links"),
        document.query_selector(".section-strip-links a.active"),
    ) else {
        return;
    };
    let strip_box = strip.get_bounding_client_rect();
    let chip_box = chip.get_bounding_client_rect();
    if chip_box.left() < strip_box.left() || chip_box.right() > strip_box.right() {
        strip.scroll_by_with_x_and_y(chip_box.left() - strip_box.left() - 16.0, 0.0);
    }
}

// NOTE(ts): matches the fixed topbar plus sticky section strip; keep in step with
// `scroll-padding-top` in style.css so a section counts as current once its heading clears the bars.
const SPY_OFFSET_PX: f64 = 150.0;

fn section_in_view(view: View) -> Option<&'static str> {
    let document = document();
    let sections = view_sections(view);
    // NOTE(ts): the last sections can be too short to reach the bar, so at the page end the
    // threshold widens to half the viewport and the final section can still become current.
    let window = window();
    let viewport = window
        .inner_height()
        .ok()
        .and_then(|height| height.as_f64())
        .unwrap_or(0.0);
    let scrolled = window.scroll_y().unwrap_or(0.0);
    let page = document
        .document_element()
        .map_or(0.0, |root| f64::from(root.scroll_height()));
    let at_end = scrolled + viewport >= page - 2.0;
    let threshold = if at_end {
        SPY_OFFSET_PX.max(viewport / 2.0)
    } else {
        SPY_OFFSET_PX
    };
    let mut current = sections.first().map(|section| section.id);
    for section in sections {
        let Some(element) = document.get_element_by_id(section.id) else {
            continue;
        };
        if element.get_bounding_client_rect().top() <= threshold {
            current = Some(section.id);
        } else {
            break;
        }
    }
    current
}

#[component]
fn DesignPointer(href: &'static str, children: Children) -> impl IntoView {
    view! {
        <a class="design-pointer" href=href>
            <span class="design-pointer-tag">"Design changes this"</span>
            <span class="design-pointer-text">{children()}</span>
            <ArrowIcon />
        </a>
    }
}

#[component]
fn App() -> impl IntoView {
    let (menu_open, set_menu_open) = signal(false);
    let (active_flow, set_active_flow) = signal(FlowKind::Command);
    let (active_build_tab, set_active_build_tab) = signal(BuildTab::Model);
    let initial_anchor = current_anchor();
    let (active_view, set_active_view) = signal(view_for_anchor(&initial_anchor));
    let (active_anchor, set_active_anchor) = signal(initial_anchor.clone());
    if !initial_anchor.is_empty() {
        scroll_to_anchor(initial_anchor);
    }

    let hash_listener = window_event_listener(leptos::ev::hashchange, move |_| {
        let anchor = current_anchor();
        set_active_view.set(view_for_anchor(&anchor));
        set_active_anchor.set(anchor.clone());
        set_menu_open.set(false);
        scroll_to_anchor(anchor);
    });
    on_cleanup(move || hash_listener.remove());

    // NOTE(ts): scroll spy. Reads layout at most once per frame and only writes a signal, so
    // scrolling never forces a reflow; the listener is dropped on cleanup so hot reload re-mounts cleanly.
    let spy_queued = StoredValue::new(false);
    let scroll_listener = window_event_listener(leptos::ev::scroll, move |_| {
        if spy_queued.get_value() {
            return;
        }
        spy_queued.set_value(true);
        request_animation_frame(move || {
            spy_queued.set_value(false);
            if let Some(anchor) = section_in_view(active_view.get_untracked())
                && active_anchor.get_untracked() != anchor
            {
                set_active_anchor.set(anchor.to_owned());
            }
        });
    });
    on_cleanup(move || scroll_listener.remove());

    // NOTE(ts): on narrow screens the strip scrolls sideways; keep the current chip visible in it.
    Effect::new(move |_| {
        active_anchor.track();
        active_view.track();
        request_animation_frame(reveal_current_chip);
    });

    let view_link = move |view: View, href: &'static str, label: &'static str| {
        view! {
            <a
                class="view-link"
                href=href
                class:active=move || active_view.get() == view
                aria-current=move || if active_view.get() == view { "page" } else { "false" }
            >{label}</a>
        }
    };

    view! {
            <div class="page-shell">
                <header class="topbar">
                    <a class="brand" href="#top" on:click=move |_| set_menu_open.set(false)>
                        <Mark />
                        <span class="brand-word">"myko"</span>
                        <span class="brand-version">"federation"</span>
                    </a>

                    <button
                        class="menu-toggle"
                        class:is-open=move || menu_open.get()
                        aria-label="Toggle navigation"
                        aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                        on:click=move |_| set_menu_open.update(|open| *open = !*open)
                    >
                        <span></span><span></span>
                    </button>

                    <nav class="topnav" class:is-open=move || menu_open.get() aria-label="Site views">
                        {view_link(View::Today, "#model", "How it works today")}
                        {view_link(View::Design, "#start", "Design and status")}
                        <a class="nav-source" href=REPOSITORY target="_blank" rel="noreferrer">
                            "Source" <ArrowIcon />
                        </a>
                    </nav>
                </header>

                <main id="top">
                    <section class="doc-header section-pad">
                        <MyceliumField />
                        <div class="doc-header-copy">
                            <div class="eyebrow-row">
                                <span class="eyebrow">"Architecture field guide"</span>
                                <span class="source-revision">
                                    "branch " <b>{SOURCE_BRANCH}</b>
                                    " · revision " <b>{SOURCE_REVISION}</b>
                                    " · " <b>{SOURCE_STATE}</b>
                                </span>
                            </div>
                            <h1>"Myko federation"</h1>
                            <p class="doc-header-lede">
                                "Myko is a typed application framework for building durable, reactive, federated systems—without making application code own replay, cursors, replication, or transport mechanics."
                            </p>
                        </div>
                        <div class="view-cards" role="group" aria-label="Two halves of this guide">
                            <a class="view-card view-card-today" href="#model" class:active=move || active_view.get() == View::Today>
                                <span class="view-card-label">"01–05 · How it works today"</span>
                                <b>"The system as built in September"</b>
                                <small>"Model, runtime traces, application shape, topology, crates. Describes code that exists."</small>
                            </a>
                            <a class="view-card view-card-design" href="#start" class:active=move || active_view.get() == View::Design>
                                <span class="view-card-label">"06–15 · The design and where it stands"</span>
                                <b>"The agreed federation design, and its status"</b>
                                <small>"Thirteen rules, most not built yet; partitions; the scope model; branch state as of 28 November."</small>
                            </a>
                        </div>
                    </section>

                    <nav class="section-strip" aria-label="Sections">
                        <span class="section-strip-view">
                            {move || match active_view.get() {
                                View::Today => "Today",
                                View::Design => "Design",
                            }}
                        </span>
                        <div class="section-strip-links">
                            <For
                                each=move || view_sections(active_view.get()).iter().copied()
                                key=|section| section.id
                                children=move |section| view! {
                                    <a
                                        href=format!("#{}", section.id)
                                        class:active=move || active_anchor.get() == section.id
                                        aria-current=move || {
                                            if active_anchor.get() == section.id { "location" } else { "false" }
                                        }
                                    >
                                        <span>{section.number}</span>{section.label}
                                    </a>
                                }
                            />
                        </div>
                    </nav>

                    <div class="view view-today" hidden=move || active_view.get() != View::Today>
    <section class="thesis section-pad" id="model">
                        <div class="section-intro">
                            <span class="section-number">"01"</span>
                            <div>
                                <p class="kicker">"The working model"</p>
                                <h2>"The working model: services, execution, projections"</h2>
                            </div>
                            <p class="section-summary">
                                "Myko keeps domain semantics in the application and pushes distributed-systems mechanics below a narrow typed boundary."
                            </p>
                        </div>

                        <div class="truth-grid">
                            <article class="truth-card truth-card-lime">
                                <div class="truth-index">"A"</div>
                                <div class="truth-graphic atomicity-graphic">
                                    <span></span><span></span><span></span>
                                    <div>"1 batch"</div>
                                </div>
                                <h3>"Services define atomicity"</h3>
                                <p>"A service is a semantic boundary—not a process or crate. One command may atomically mutate the item modules owned by that service."</p>
                                <div class="truth-foot">"service → items → commands"</div>
                            </article>

                            <article class="truth-card truth-card-orange">
                                <div class="truth-index">"B"</div>
                                <div class="truth-graphic authority-graphic">
                                    <div class="authority-origin">"origin"</div>
                                    <span></span>
                                    <div class="authority-copy">"replica"</div>
                                </div>
                                <h3>"Execution stays authoritative"</h3>
                                <p>"The node that admitted a command owns its execution. Other nodes may replicate and query the lifecycle, but never turn it into duplicate work."</p>
                                <DesignPointer href="#fed-work">"In the agreed design nothing has a home node (rule 4, not built yet)."</DesignPointer>
                                <div class="truth-foot">"facts travel · authority does not"</div>
                            </article>

                            <article class="truth-card truth-card-cyan">
                                <div class="truth-index">"C"</div>
                                <div class="truth-graphic projection-graphic">
                                    <div class="event-dots"><i></i><i></i><i></i><i></i></div>
                                    <span></span>
                                    <div class="projection-box">"view"</div>
                                </div>
                                <h3>"Everything current is a projection"</h3>
                                <p>"Durable history is replayed into typed item state. Queries, reports, views, and UI cells are retained projections over that state."</p>
                                <div class="truth-foot">"history → state → reactive graph"</div>
                            </article>
                        </div>

                        <div class="model-stack">
                            <div class="model-stack-copy">
                                <p class="kicker">"Separation of concerns"</p>
                                <h3>"The application describes meaning; Myko carries time and distance."</h3>
                                <p>"Application code owns types, invariants, scopes, handlers, queries, views, and access policy. Myko owns identity, immutable history, current-state materialization, resumable subscriptions, persistence, and replication."</p>
                                <SourceBadge path="README.md" />
                            </div>
                            <div class="layer-stack" role="group" aria-label="Myko architecture layers">
                                <div class="layer-row layer-app">
                                    <span class="layer-no">"L0"</span>
                                    <div><b>"Application vertical slices"</b><small>"services · items · commands · queries · reports · views"</small></div>
                                    <code>"your crates"</code>
                                </div>
                                <div class="layer-row layer-runtime">
                                    <span class="layer-no">"L1"</span>
                                    <div><b>"Application runtime"</b><small>"catalog · handlers · resources · Hyphae graph"</small></div>
                                    <code>"myko"</code>
                                </div>
                                <div class="layer-row layer-core">
                                    <span class="layer-no">"L2"</span>
                                    <div><b>"Federation semantics"</b><small>"command lifecycle · log · scopes · projections · follows"</small></div>
                                    <code>"myko-federation"</code>
                                </div>
                                <div class="layer-row layer-session">
                                    <span class="layer-no">"L3"</span>
                                    <div><b>"Authorized sessions"</b><small>"versioned requests · routing · snapshot/live boundaries"</small></div>
                                    <code>"wire + session"</code>
                                </div>
                                <div class="layer-row layer-adapters">
                                    <span class="layer-no">"L4"</span>
                                    <div><b>"Replaceable mechanisms"</b><small>"Redb · Iroh · Unix socket · WebSocket edge"</small></div>
                                    <code>"adapters"</code>
                                </div>
                            </div>
                        </div>
                    </section>

                    <section class="runtime section-pad section-dark" id="runtime">
                        <div class="section-intro section-intro-light">
                            <span class="section-number">"02"</span>
                            <div>
                                <p class="kicker">"Runtime traces"</p>
                                <h2>"Runtime traces: command, reactive state, replication"</h2>
                            </div>
                            <p class="section-summary">
                                "Each tab traces one path through the runtime as built. Execution, state, and replication take different paths on purpose."
                            </p>
                        </div>

                        <div class="flow-tabs" role="tablist" aria-label="Runtime flow">
                            <button
                                role="tab"
                                id="runtime-tab-command"
                                aria-controls="runtime-panel"
                                class:active=move || active_flow.get() == FlowKind::Command
                                aria-selected=move || if active_flow.get() == FlowKind::Command { "true" } else { "false" }
                                on:click=move |_| set_active_flow.set(FlowKind::Command)
                            ><span>"01"</span>"Command"</button>
                            <button
                                role="tab"
                                id="runtime-tab-state"
                                aria-controls="runtime-panel"
                                class:active=move || active_flow.get() == FlowKind::State
                                aria-selected=move || if active_flow.get() == FlowKind::State { "true" } else { "false" }
                                on:click=move |_| set_active_flow.set(FlowKind::State)
                            ><span>"02"</span>"Reactive state"</button>
                            <button
                                role="tab"
                                id="runtime-tab-replication"
                                aria-controls="runtime-panel"
                                class:active=move || active_flow.get() == FlowKind::Replication
                                aria-selected=move || if active_flow.get() == FlowKind::Replication { "true" } else { "false" }
                                on:click=move |_| set_active_flow.set(FlowKind::Replication)
                            ><span>"03"</span>"Replication"</button>
                        </div>

                        <div
                            class="flow-layout"
                            id="runtime-panel"
                            role="tabpanel"
                            aria-labelledby=move || match active_flow.get() {
                                FlowKind::Command => "runtime-tab-command",
                                FlowKind::State => "runtime-tab-state",
                                FlowKind::Replication => "runtime-tab-replication",
                            }
                        >
                            <div class="flow-steps">
                                <For
                                    each=move || flow_steps(active_flow.get()).iter().copied()
                                    key=|step| step.title
                                    children=move |step| view! {
                                        <article class="flow-step">
                                            <div class="flow-number">{step.number}</div>
                                            <div class="flow-body">
                                                <div class="flow-heading">
                                                    <h3>{step.title}</h3>
                                                    <span>{step.owner}</span>
                                                </div>
                                                <p>{step.detail}</p>
                                            </div>
                                        </article>
                                    }
                                />
                            </div>

                            <div class="flow-aside" role="note">
                                <div class="flow-culture" aria-hidden="true">
                                    <MyceliumField />
                                    <Mark />
                                </div>
                                <div class="flow-note">
                                    <span class="note-label">{move || flow_note(active_flow.get()).0}</span>
                                    <p>{move || flow_note(active_flow.get()).1}</p>
                                </div>
                                <Show when=move || active_flow.get() == FlowKind::Command>
                                    <DesignPointer href="#rules">"Rule 4 of the design removes the owning node. See the rule status board."</DesignPointer>
                                </Show>
                                <SourceBadge path="libs/myko/federation/src/lib.rs" />
                            </div>
                        </div>

                        <div class="lifecycle-strip">
                            <div>
                                <span class="lifecycle-dot lifecycle-dot-open"></span>
                                <small>"submitted"</small>
                            </div>
                            <i></i>
                            <div>
                                <span class="lifecycle-dot lifecycle-dot-active"></span>
                                <small>"executing"</small>
                            </div>
                            <i></i>
                            <div class="lifecycle-terminal-group">
                                <span class="lifecycle-dot lifecycle-dot-done"></span>
                                <small>"committed"</small>
                                <span class="lifecycle-alternates">"or rejected · retrying · cancelled"</span>
                            </div>
                            <div class="lifecycle-caption">"observable durable lifecycle"</div>
                        </div>
                    </section>

                    <section class="build section-pad" id="build">
                        <div class="section-intro">
                            <span class="section-number">"03"</span>
                            <div>
                                <p class="kicker">"Application shape"</p>
                                <h2>"Building an application: model, intent, handler, composition"</h2>
                            </div>
                            <p class="section-summary">
                                "Forrest is the proof application: entities, commands, queries, and handlers live together; transport and supervision stay outside."
                            </p>
                        </div>

                        <div class="build-workbench">
                            <div class="build-tabs" role="tablist" aria-label="Application build steps">
                                <button
                                    role="tab"
                                    id="build-tab-model"
                                    aria-controls="build-panel"
                                    aria-selected=move || if active_build_tab.get() == BuildTab::Model { "true" } else { "false" }
                                    class:active=move || active_build_tab.get() == BuildTab::Model
                                    on:click=move |_| set_active_build_tab.set(BuildTab::Model)
                                ><span>"01"</span><b>"Model"</b><small>"service + item"</small></button>
                                <button
                                    role="tab"
                                    id="build-tab-command"
                                    aria-controls="build-panel"
                                    aria-selected=move || if active_build_tab.get() == BuildTab::Command { "true" } else { "false" }
                                    class:active=move || active_build_tab.get() == BuildTab::Command
                                    on:click=move |_| set_active_build_tab.set(BuildTab::Command)
                                ><span>"02"</span><b>"Intent"</b><small>"typed command"</small></button>
                                <button
                                    role="tab"
                                    id="build-tab-handler"
                                    aria-controls="build-panel"
                                    aria-selected=move || if active_build_tab.get() == BuildTab::Handler { "true" } else { "false" }
                                    class:active=move || active_build_tab.get() == BuildTab::Handler
                                    on:click=move |_| set_active_build_tab.set(BuildTab::Handler)
                                ><span>"03"</span><b>"Execute"</b><small>"bounded handler"</small></button>
                                <button
                                    role="tab"
                                    id="build-tab-compose"
                                    aria-controls="build-panel"
                                    aria-selected=move || if active_build_tab.get() == BuildTab::Compose { "true" } else { "false" }
                                    class:active=move || active_build_tab.get() == BuildTab::Compose
                                    on:click=move |_| set_active_build_tab.set(BuildTab::Compose)
                                ><span>"04"</span><b>"Compose"</b><small>"application node"</small></button>
                            </div>

                            <div
                                class="build-example"
                                id="build-panel"
                                role="tabpanel"
                                aria-labelledby=move || match active_build_tab.get() {
                                    BuildTab::Model => "build-tab-model",
                                    BuildTab::Command => "build-tab-command",
                                    BuildTab::Handler => "build-tab-handler",
                                    BuildTab::Compose => "build-tab-compose",
                                }
                            >
                                <div class="example-copy">
                                    <span class="example-eyebrow">{move || build_example(active_build_tab.get()).eyebrow}</span>
                                    <h3>{move || build_example(active_build_tab.get()).title}</h3>
                                    <p>{move || build_example(active_build_tab.get()).detail}</p>
                                    <div class="example-source">
                                        <span class="source-dot"></span>
                                        {move || build_example(active_build_tab.get()).source}
                                    </div>
                                </div>
                                <div class="code-window">
                                    <div class="code-toolbar">
                                        <span></span><span></span><span></span>
                                        <em>"forrest / rust"</em>
                                    </div>
                                    <pre><code>{move || build_example(active_build_tab.get()).code}</code></pre>
                                </div>
                            </div>
                        </div>

                        <div class="boundary-callout">
                            <div class="boundary-copy">
                                <span class="callout-tag">"THE APPLICATION BOUNDARY"</span>
                                <h3>"Domain intent goes in; Myko envelopes stay behind the adapter."</h3>
                                <p>"Types like `DeclaredCommand<C>`, transport `CommandRequest`, replication cursors, and event envelopes are execution machinery. A feature-facing API should expose `messenger.send(message)` and construct those details at its Myko edge."</p>
                            </div>
                            <div class="boundary-diagram">
                                <div class="boundary-public">
                                    <small>"APP API"</small>
                                    <code>"messenger.send(message)"</code>
                                </div>
                                <div class="boundary-gate">
                                    <span></span><b>"adapter"</b><span></span>
                                </div>
                                <div class="boundary-internal">
                                    <small>"MYKO INTERNAL"</small>
                                    <code>"DeclaredCommand<SendAgentMessage>"</code>
                                    <code>"CommandRequest + cursor"</code>
                                </div>
                            </div>
                        </div>
                    </section>

                    <section class="federation section-pad section-cream" id="federation">
                        <div class="section-intro">
                            <span class="section-number">"04"</span>
                            <div>
                                <p class="kicker">"Distributed environment"</p>
                                <h2>"Nodes, sessions and transports"</h2>
                            </div>
                            <p class="section-summary">
                                "The node does not depend on a socket protocol. Sessions present one authorized request model across native, owner-local, and optional compatibility edges."
                            </p>
                        </div>

                        <div class="mesh-stage" role="group" aria-label="Distributed Myko node topology">
                            <MyceliumField />
                            <div class="mesh-node mesh-node-authority">
                                <div class="mesh-node-head">
                                    <span class="mesh-status"></span>
                                    <b>"Node A"</b>
                                    <em>"authoritative"</em>
                                </div>
                                <div class="mesh-node-body">
                                    <span>"ApplicationHost"</span>
                                    <span>"Redb journal"</span>
                                    <span>"Iroh endpoint"</span>
                                </div>
                                <div class="mesh-scope">"scope / agent:iris"</div>
                            </div>

                            <div class="mesh-node mesh-node-replica">
                                <div class="mesh-node-head">
                                    <span class="mesh-status mesh-status-cyan"></span>
                                    <b>"Node B"</b>
                                    <em>"follower"</em>
                                </div>
                                <div class="mesh-node-body">
                                    <span>"Remote projection"</span>
                                    <span>"Durable cursor"</span>
                                    <span>"Peer supervisor"</span>
                                </div>
                                <div class="mesh-scope">"source / node:a"</div>
                            </div>

                            <div class="mesh-client mesh-client-native">
                                <span>"native client"</span>
                                <small>"Iroh typed streams"</small>
                            </div>
                            <div class="mesh-client mesh-client-local">
                                <span>"local app"</span>
                                <small>"protected Unix socket"</small>
                            </div>
                            <div class="mesh-client mesh-client-web">
                                <span>"short-lived edge"</span>
                                <small>"optional WebSocket"</small>
                            </div>

                            <div class="mesh-link mesh-link-replication">
                                <i></i><span>"immutable batches + checkpoint"</span><i></i>
                            </div>
                            <div class="mesh-link mesh-link-native"><i></i></div>
                            <div class="mesh-link mesh-link-local"><i></i></div>
                            <div class="mesh-link mesh-link-web"><i></i></div>

                            <div class="mesh-legend">
                                <span><i class="legend-authority"></i>"executes local work"</span>
                                <span><i class="legend-replica"></i>"materializes remote facts"</span>
                                <span><i class="legend-edge"></i>"authorized request edge"</span>
                            </div>
                        </div>

                        <p class="today-note">
                            "This topology shows one authoritative node per scope, as built. "
                            <a href="#design">"The federation design"</a>
                            " replaces the authoritative node with work any holder of a copy can pick up."
                        </p>

                        <div class="federation-grid">
                            <article>
                                <span class="card-icon">"ID"</span>
                                <h3>"Identity before topology"</h3>
                                <p>"A native descriptor binds cryptographic transport identity to the stable source log. Pinned followers reject a different source before ingesting history."</p>
                                <SourceBadge path="libs/myko/iroh/src/lib.rs" />
                            </article>
                            <article>
                                <span class="card-icon">"AU"</span>
                                <h3>"Authorization stays live"</h3>
                                <p>"The principal comes from the authenticated session. Reads, pages, and open streams are authorized independently; policy revision can close a stream immediately."</p>
                                <SourceBadge path="libs/myko/session/src/lib.rs" />
                            </article>
                            <article>
                                <span class="card-icon">"RX"</span>
                                <h3>"Reconnect is a state"</h3>
                                <p>"Reactive clients keep their last coherent value, publish resynchronizing liveness, then rebuild from a fresh gap-free snapshot/follow boundary."</p>
                                <SourceBadge path="libs/myko/federation/src/reactive.rs" />
                            </article>
                        </div>

                        <div class="durable-node-band">
                            <div>
                                <p class="kicker">"The production composition"</p>
                                <h3>"Node"</h3>
                            </div>
                            <p>"Restores a stable Myko node ID, Iroh secret, immutable Redb journal, configured peers, and source-aware follower cursors from one data directory."</p>
                            <SourceBadge path="libs/myko/node/src/lib.rs" />
                        </div>
                    </section>

                    <section class="crate-atlas section-pad" id="crates">
                        <div class="section-intro section-intro-light">
                            <span class="section-number">"05"</span>
                            <div>
                                <p class="kicker">"Implementation boundaries"</p>
                                <h2>"Crate atlas"</h2>
                            </div>
                            <p class="section-summary">
                                "The split keeps the semantic core transport-neutral while allowing storage, network, local, and UI mechanisms to evolve independently."
                            </p>
                        </div>

                        <p class="today-note">
                            "Which crates belong to Myko as shipped, to partitions, or to federation: "
                            <a href="#crate-map">"crate map"</a>
                            "."
                        </p>

                        <div class="crate-list">
                            <For
                                each=move || CRATES.iter().copied()
                                key=|crate_info| crate_info.name
                                children=move |crate_info| {
                                    let href = source_url(crate_info.path);
                                    view! {
                                        <a class="crate-row" href=href target="_blank" rel="noreferrer">
                                            <span class="crate-layer">{crate_info.layer}</span>
                                            <h3>{crate_info.name}</h3>
                                            <p>{crate_info.summary}</p>
                                            <span class="crate-arrow"><ArrowIcon /></span>
                                        </a>
                                    }
                                }
                            />
                        </div>

                        <div class="status-grid">
                            <article class="status-card status-shipped">
                                <div class="status-card-head">
                                    <span></span>
                                    <h3>"Proven in the alpha"</h3>
                                </div>
                                <ul>
                                    <li>"Typed services, items, commands, queries, reports, and views"</li>
                                    <li>"Durable command control and atomic item batches"</li>
                                    <li>"Redb restart recovery and source-aware Iroh followers"</li>
                                    <li>"Paginated current state and snapshot-then-live subscriptions"</li>
                                    <li>"Scoped access control, revocation, peer supervision, and pairing"</li>
                                </ul>
                            </article>
                            <article class="status-card status-active">
                                <div class="status-card-head">
                                    <span></span>
                                    <h3>"Active design surface"</h3>
                                </div>
                                <ul>
                                    <li>"Multi-writer reconciliation and selective coordination"</li>
                                    <li>"Scoped readiness and coordinated invariants"</li>
                                    <li>"Snapshots, retention, and richer cross-source derived views"</li>
                                    <li>"Discovery, pairing UX, and production mobile/TUI clients"</li>
                                    <li>"A cleaner application facade over internal command mechanics"</li>
                                </ul>
                                <a class="status-card-link" href="#rules">"Where each design rule stands now" <ArrowIcon /></a>
                            </article>
                        </div>
                    </section>

    </div>

                    <div
                        class="view view-design"
                        hidden=move || active_view.get() != View::Design
                        on:click=|event| apply_rule_filter(&event)
                        inner_html=GUIDE_HTML
                    ></div>
                </main>

                <footer>
                    <a class="brand brand-footer" href="#top"><Mark /><span class="brand-word">"myko"</span></a>
                    <p>"Typed, event-sourced, federated applications."</p>
                    <div class="footer-revision">
                        <span class="source-dot"></span>
                        {format!("source lens {SOURCE_BRANCH}@{SOURCE_REVISION} · {SOURCE_STATE}")}
                    </div>
                </footer>
            </div>
        }
}

fn main() {
    mount_to_body(App);
}
