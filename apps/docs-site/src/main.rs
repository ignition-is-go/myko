use leptos::mount::mount_to_body;
use leptos::prelude::*;
use leptos::wasm_bindgen::JsCast;


const GUIDE_HTML: &str = include_str!("../content/guide.html");

#[derive(Clone, Copy)]
struct NavSection {
    id: &'static str,
    number: &'static str,
    /// The top-level group a section opens, shown as a label before its chip.
    group: Option<&'static str>,
    label: &'static str,
}

// NOTE(ts): must list the `<section id>`s of content/guide.html in order; the scroll spy walks it.
const SECTIONS: &[NavSection] = &[
    NavSection {
        id: "overview",
        number: "01",
        group: Some("Start"),
        label: "What Myko is",
    },
    NavSection {
        id: "items",
        number: "02",
        group: Some("Building blocks"),
        label: "Entities",
    },
    NavSection {
        id: "commands",
        number: "03",
        group: None,
        label: "Commands",
    },
    NavSection {
        id: "reads",
        number: "04",
        group: None,
        label: "Views",
    },
    NavSection {
        id: "reactive",
        number: "05",
        group: None,
        label: "Reactive layer",
    },
    NavSection {
        id: "search",
        number: "06",
        group: None,
        label: "Search",
    },
    NavSection {
        id: "federation",
        number: "07",
        group: Some("Nodes"),
        label: "Nodes and types",
    },
    NavSection {
        id: "graph",
        number: "08",
        group: None,
        label: "Entities and edges",
    },
    NavSection {
        id: "walks",
        number: "09",
        group: None,
        label: "Walks",
    },
    NavSection {
        id: "roles",
        number: "10",
        group: None,
        label: "Roles",
    },
    NavSection {
        id: "history",
        number: "11",
        group: None,
        label: "History",
    },
    NavSection {
        id: "work",
        number: "12",
        group: None,
        label: "Work",
    },
    NavSection {
        id: "collisions",
        number: "13",
        group: None,
        label: "Collisions",
    },
    NavSection {
        id: "strict",
        number: "14",
        group: None,
        label: "Strict",
    },
    NavSection {
        id: "storage",
        number: "15",
        group: Some("Running a node"),
        label: "Storage",
    },
    NavSection {
        id: "undo",
        number: "16",
        group: None,
        label: "Undo",
    },
    NavSection {
        id: "operations",
        number: "17",
        group: None,
        label: "Operations",
    },
    NavSection {
        id: "identity",
        number: "18",
        group: Some("People and access"),
        label: "Ownership",
    },
    NavSection {
        id: "auth",
        number: "19",
        group: None,
        label: "Sign-in",
    },
    NavSection {
        id: "access",
        number: "20",
        group: None,
        label: "Access",
    },
    NavSection {
        id: "removal",
        number: "21",
        group: None,
        label: "Removal",
    },
    NavSection {
        id: "connections",
        number: "22",
        group: None,
        label: "Connections",
    },
    NavSection {
        id: "modeling",
        number: "23",
        group: Some("Guides"),
        label: "Modelling",
    },
    NavSection {
        id: "photos",
        number: "24",
        group: None,
        label: "Photo app",
    },
    NavSection {
        id: "availability",
        number: "25",
        group: Some("Reference"),
        label: "Availability",
    },
];

/// The availability marker every capability in the guide carries as `data-mk`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Marker {
    Built,
    Partly,
    NotBuilt,
    DesignOpen,
}

impl Marker {
    const ALL: [Self; 4] = [Self::Built, Self::Partly, Self::NotBuilt, Self::DesignOpen];

    fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|marker| marker.key() == value)
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Partly => "partly",
            Self::NotBuilt => "not",
            Self::DesignOpen => "open",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Built => "Built",
            Self::Partly => "Partly built",
            Self::NotBuilt => "Not built",
            Self::DesignOpen => "Design open",
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Tally {
    built: usize,
    partly: usize,
    not_built: usize,
    design_open: usize,
}

impl Tally {
    const fn slot(&mut self, marker: Marker) -> &mut usize {
        match marker {
            Marker::Built => &mut self.built,
            Marker::Partly => &mut self.partly,
            Marker::NotBuilt => &mut self.not_built,
            Marker::DesignOpen => &mut self.design_open,
        }
    }

    const fn add(&mut self, marker: Marker) {
        let slot = self.slot(marker);
        *slot = slot.saturating_add(1);
    }

    const fn count(&self, marker: Marker) -> usize {
        match marker {
            Marker::Built => self.built,
            Marker::Partly => self.partly,
            Marker::NotBuilt => self.not_built,
            Marker::DesignOpen => self.design_open,
        }
    }

    const fn total(&self) -> usize {
        self.built
            .saturating_add(self.partly)
            .saturating_add(self.not_built)
            .saturating_add(self.design_open)
    }

    /// A section is built only when every capability in it is; open only when every one is unspecified.
    const fn rollup(&self) -> Marker {
        if self.count(Marker::Built) == self.total() {
            Marker::Built
        } else if self.count(Marker::Built) > 0 || self.count(Marker::Partly) > 0 {
            Marker::Partly
        } else if self.count(Marker::DesignOpen) == self.total() {
            Marker::DesignOpen
        } else {
            Marker::NotBuilt
        }
    }

    fn describe(&self) -> String {
        Marker::ALL
            .into_iter()
            .filter(|marker| self.count(*marker) > 0)
            .map(|marker| format!("{} {}", self.count(marker), marker.label().to_lowercase()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn elements(root: &leptos::web_sys::Element, selector: &str) -> Vec<leptos::web_sys::Element> {
    let Ok(list) = root.query_selector_all(selector) else {
        return Vec::new();
    };
    (0..list.length())
        .filter_map(|index| list.item(index))
        .filter_map(|node| node.dyn_into::<leptos::web_sys::Element>().ok())
        .collect()
}

fn pill(marker: Marker) -> Option<leptos::web_sys::Element> {
    let pill = document().create_element("span").ok()?;
    pill.set_class_name(&format!("mk mk-{}", marker.key()));
    pill.set_text_content(Some(marker.label()));
    Some(pill)
}

fn marker_of(element: &leptos::web_sys::Element) -> Option<Marker> {
    element
        .get_attribute("data-mk")
        .as_deref()
        .and_then(Marker::parse)
}

// NOTE(ts): the markers live only as `data-mk` in guide.html; pills, section markers and the summary
// are all derived from them here, so the summary cannot disagree with the sections.
const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "false", "fn", "for", "if",
    "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static",
    "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while",
];

fn push_escaped(out: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
}

fn push_token(out: &mut String, class: &str, text: &str) {
    out.push_str("<span class=\"tok-");
    out.push_str(class);
    out.push_str("\">");
    push_escaped(out, text);
    out.push_str("</span>");
}

// NOTE(ts): a small Rust tokenizer, enough to colour the excerpts on this page. It marks comments, strings,
// attributes, keywords, type names, macro and function calls, numbers and lifetimes, and leaves the rest as text.
fn highlight_rust(source: &str) -> String {
    let mut out = String::with_capacity(source.len().saturating_mul(2));
    let mut chars = source.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '/' && chars.peek() == Some(&'/') {
            let mut text = String::from(character);
            while let Some(next) = chars.next_if(|next| *next != '\n') {
                text.push(next);
            }
            push_token(&mut out, "com", &text);
        } else if character == '"' {
            let mut text = String::from(character);
            let mut escaped = false;
            for next in chars.by_ref() {
                text.push(next);
                if escaped {
                    escaped = false;
                } else if next == '\\' {
                    escaped = true;
                } else if next == '"' {
                    break;
                }
            }
            push_token(&mut out, "str", &text);
        } else if character == '#' && matches!(chars.peek(), Some('[' | '!')) {
            let mut text = String::from(character);
            let mut depth = 0_u32;
            for next in chars.by_ref() {
                text.push(next);
                if next == '[' {
                    depth = depth.saturating_add(1);
                } else if next == ']' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
            }
            push_token(&mut out, "attr", &text);
        } else if character.is_alphabetic() || character == '_' {
            let mut word = String::from(character);
            while let Some(next) = chars.next_if(|next| next.is_alphanumeric() || *next == '_') {
                word.push(next);
            }
            let class = if RUST_KEYWORDS.contains(&word.as_str()) {
                Some("kw")
            } else if chars.peek() == Some(&'!') {
                Some("mac")
            } else if word.chars().next().is_some_and(char::is_uppercase) {
                Some("ty")
            } else if chars.peek() == Some(&'(') {
                Some("fn")
            } else {
                None
            };
            match class {
                Some(class) => push_token(&mut out, class, &word),
                None => push_escaped(&mut out, &word),
            }
        } else if character.is_ascii_digit() {
            let mut number = String::from(character);
            while let Some(next) = chars.next_if(|next| next.is_alphanumeric() || *next == '_') {
                number.push(next);
            }
            push_token(&mut out, "num", &number);
        } else if character == '\'' {
            let mut text = String::from(character);
            while let Some(next) = chars.next_if(|next| next.is_alphanumeric() || *next == '_') {
                text.push(next);
            }
            if chars.next_if_eq(&'\'').is_some() {
                text.push('\'');
                push_token(&mut out, "str", &text);
            } else if text.len() > 1 {
                push_token(&mut out, "ty", &text);
            } else {
                push_escaped(&mut out, &text);
            }
        } else {
            let mut buffer = [0_u8; 4];
            push_escaped(&mut out, character.encode_utf8(&mut buffer));
        }
    }
    out
}

fn highlight_code_blocks() {
    let Ok(Some(guide)) = document().query_selector(".guide") else {
        return;
    };
    for block in elements(&guide, "pre code") {
        if let Some(text) = block.text_content() {
            block.set_inner_html(&highlight_rust(&text));
        }
    }
}

fn render_markers() {
    let Ok(Some(guide)) = document().query_selector(".guide") else {
        return;
    };
    for item in elements(&guide, "[data-mk]") {
        let Some(marker) = marker_of(&item) else {
            continue;
        };
        for slot in elements(&item, "span.mk") {
            slot.set_class_name(&format!("mk mk-{}", marker.key()));
            slot.set_text_content(Some(marker.label()));
        }
    }

    let Some(rows) = document().get_element_by_id("summary-rows") else {
        return;
    };
    rows.set_inner_html("");
    let mut rules = Tally::default();
    let mut parts = Tally::default();
    for section in elements(&guide, "section[data-part]") {
        let mut tally = Tally::default();
        for marker in elements(&section, "[data-mk]").iter().filter_map(marker_of) {
            tally.add(marker);
            rules.add(marker);
        }
        if tally.total() == 0 {
            continue;
        }
        let rollup = tally.rollup();
        parts.add(rollup);
        if let (Ok(Some(slot)), Some(badge)) = (section.query_selector(".section-mk"), pill(rollup))
        {
            slot.set_inner_html("");
            let _ = slot.append_child(&badge);
        }
        let _ = append_summary_row(&rows, &section, rollup, &tally);
        fill_strip_count(&section.id(), rollup, &tally);
    }
    if let Some(counts) = document().get_element_by_id("overview-counts") {
        counts.set_text_content(Some(&format!(
            "Of the {} capabilities on this page: {}.",
            rules.total(),
            rules.describe()
        )));
    }
    if let Some(totals) = document().get_element_by_id("summary-totals") {
        totals.set_text_content(Some(&format!(
            "{} sections: {}. {} capabilities: {}.",
            parts.total(),
            parts.describe(),
            rules.total(),
            rules.describe()
        )));
    }
}

/// Shows how many of a section's capabilities are built, beside its link in the section list.
fn fill_strip_count(section_id: &str, rollup: Marker, tally: &Tally) {
    let selector = format!(".section-strip-links a[href=\"#{section_id}\"] .strip-count");
    let Ok(Some(slot)) = document().query_selector(&selector) else {
        return;
    };
    slot.set_class_name(&format!("strip-count mk-{}", rollup.key()));
    slot.set_text_content(Some(&format!("{}/{}", tally.count(Marker::Built), tally.total())));
    let _ = slot.set_attribute("title", &tally.describe());
}

fn append_summary_row(
    rows: &leptos::web_sys::Element,
    section: &leptos::web_sys::Element,
    rollup: Marker,
    tally: &Tally,
) -> Option<()> {
    let document = document();
    let row = document.create_element("tr").ok()?;
    row.set_attribute("data-mk", rollup.key()).ok()?;
    let name = document.create_element("td").ok()?;
    let link = document.create_element("a").ok()?;
    link.set_attribute("href", &format!("#{}", section.id()))
        .ok()?;
    link.set_text_content(section.get_attribute("data-part").as_deref());
    name.append_child(&link).ok()?;
    let status = document.create_element("td").ok()?;
    let badge = pill(rollup)?;
    status.append_child(&badge).ok()?;
    let counts = document.create_element("td").ok()?;
    counts.set_text_content(Some(&tally.describe()));
    for cell in [name, status, counts] {
        row.append_child(&cell).ok()?;
    }
    rows.append_child(&row).ok()?;
    Some(())
}

fn apply_marker_filter(event: &leptos::ev::MouseEvent) {
    let Some(button) = event
        .target()
        .and_then(|target| target.dyn_into::<leptos::web_sys::Element>().ok())
        .and_then(|element| element.closest("[data-f]").ok().flatten())
    else {
        return;
    };
    let (Some(filter), Ok(Some(guide))) = (
        button.get_attribute("data-f"),
        document().query_selector(".guide"),
    ) else {
        return;
    };
    let _ = guide.set_attribute("data-filter", &filter);
    for other in elements(&guide, "[data-f]") {
        let pressed = other.get_attribute("data-f").as_deref() == Some(filter.as_str());
        let _ = other.set_attribute("aria-pressed", if pressed { "true" } else { "false" });
    }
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

fn current_anchor() -> String {
    window()
        .location()
        .hash()
        .unwrap_or_default()
        .trim_start_matches('#')
        .to_owned()
}

// NOTE(ts): the guide markup is injected after the first render, so the browser's own jump on load
// can run before the target exists; scroll once it has rendered.
fn scroll_to_anchor(anchor: String) {
    request_animation_frame(move || {
        request_animation_frame(move || {
            let target = if anchor.is_empty() {
                "top".to_owned()
            } else {
                anchor
            };
            if let Some(element) = document().get_element_by_id(&target) {
                if let Ok(Some(panel)) = element.closest("details") {
                    let _ = panel.set_attribute("open", "");
                }
                element.scroll_into_view();
            }
        });
    });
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
    // NOTE(ts): the links scroll sideways as a strip on narrow screens and downwards as a sidebar on wide ones.
    if chip_box.left() < strip_box.left() || chip_box.right() > strip_box.right() {
        strip.scroll_by_with_x_and_y(chip_box.left() - strip_box.left() - 16.0, 0.0);
    }
    if chip_box.top() < strip_box.top() || chip_box.bottom() > strip_box.bottom() {
        strip.scroll_by_with_x_and_y(0.0, chip_box.top() - strip_box.top() - strip_box.height() / 3.0);
    }
}

// NOTE(ts): matches the fixed topbar plus sticky section strip; keep in step with
// `scroll-padding-top` in style.css so a section counts as current once its heading clears the bars.
const SPY_OFFSET_PX: f64 = 150.0;

fn section_in_view() -> Option<&'static str> {
    let document = document();
    // NOTE(ts): the last sections can be too short to reach the bar, so at the page end the
    // threshold widens to the whole viewport and the last section on screen becomes current.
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
        SPY_OFFSET_PX.max(viewport)
    } else {
        SPY_OFFSET_PX
    };
    let mut current = SECTIONS.first().map(|section| section.id);
    for section in SECTIONS {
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
fn App() -> impl IntoView {
    let (menu_open, set_menu_open) = signal(false);
    let initial_anchor = current_anchor();
    let (active_anchor, set_active_anchor) = signal(initial_anchor.clone());
    request_animation_frame(render_markers);
    request_animation_frame(highlight_code_blocks);
    if !initial_anchor.is_empty() {
        scroll_to_anchor(initial_anchor);
    }

    let hash_listener = window_event_listener(leptos::ev::hashchange, move |_| {
        let anchor = current_anchor();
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
            if let Some(anchor) = section_in_view()
                && active_anchor.get_untracked() != anchor
            {
                set_active_anchor.set(anchor.to_owned());
            }
        });
    });
    on_cleanup(move || scroll_listener.remove());

    // NOTE(ts): the section links scroll in their own box; keep the current one visible in it.
    Effect::new(move |_| {
        active_anchor.track();
        request_animation_frame(reveal_current_chip);
    });

    view! {
        <div class="page-shell">
            <header class="topbar">
                <a class="brand" href="#top" on:click=move |_| set_menu_open.set(false)>
                    <Mark />
                    <span class="brand-word">"myko"</span>
                    <span class="brand-version">"docs"</span>
                </a>

                <button
                    class="menu-toggle"
                    class:is-open=move || menu_open.get()
                    aria-label="Sections"
                    aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                    on:click=move |_| set_menu_open.update(|open| *open = !*open)
                >
                    <span></span><span></span>
                </button>
            </header>

            <main id="top">
                <div class="docs-layout">
                <section class="doc-header section-pad">
                    <MyceliumField />
                    <div class="doc-header-copy">
                        <div class="eyebrow-row">
                            <span class="eyebrow">"Documentation"</span>
                        </div>
                        <h1>"Myko"</h1>
                        <p class="doc-header-lede">
                            "A Rust framework for applications whose state is shared and live. Every capability is marked with whether it is available today."
                        </p>
                    </div>
                </section>

                <nav class="section-strip" class:is-open=move || menu_open.get() aria-label="Sections">
                    <span class="section-strip-view">"Sections"</span>
                    <div class="section-strip-links">
                        <For
                            each=move || SECTIONS.iter().copied()
                            key=|section| section.id
                            children=move |section| view! {
                                {section.group.map(|group| view! { <span class="strip-group">{group}</span> })}
                                <a
                                    href=format!("#{}", section.id)
                                    on:click=move |_| set_menu_open.set(false)
                                    class:active=move || active_anchor.get() == section.id
                                    aria-current=move || {
                                        if active_anchor.get() == section.id { "location" } else { "false" }
                                    }
                                >
                                    <span>{section.number}</span>
                                    <span class="strip-label">{section.label}</span>
                                    <span class="strip-count"></span>
                                </a>
                            }
                        />
                    </div>
                </nav>

                <div
                    class="view view-design"
                    on:click=|event| apply_marker_filter(&event)
                    inner_html=GUIDE_HTML
                ></div>
                </div>
            </main>

            <footer>
                <a class="brand brand-footer" href="#top"><Mark /><span class="brand-word">"myko"</span></a>
                <p>"Typed, event-sourced applications on nodes that share data directly."</p>
            </footer>
        </div>
    }
}

fn main() {
    mount_to_body(App);
}
