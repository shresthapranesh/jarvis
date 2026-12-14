//! `jarvis browser snapshot`: a page as text for a model — an outline of its
//! accessibility tree (CDP `Accessibility.getFullAXTree`, Chrome's own roles
//! and accessible names), every control tagged with a ref (`[e7]`) that
//! click/type/select take back. Pure: nodes in, text and refs out.
//!
//! ```text
//! - main:
//!   - heading "Volunteer sign-up" level=1
//!   - paragraph: Fill in the form below to join the river clean-up on Saturday.
//!   - form:
//!     - textbox "Full name" [e4] required
//!     - combobox "Shift" [e5] value="Afternoon (1–5)" options: Morning (8–12) | Afternoon (1–5) | All day
//!     - button "Sign me up" [e9]
//! ```
//!
//! Wrappers with no meaning of their own (`generic`, `none`, labels, inline
//! emphasis) are dropped and their content lifted; text a name already says
//! (a heading's, a link's, a label beside its field) is said once; a
//! container holding one thing is one line (`banner > navigation:`); a row of
//! plain cells is one line (`row: Day | Spots`). A ref is a DOM node
//! (`backendDOMNodeId`): `act.rs` resolves it, and refuses one from another
//! document (`Refs::loader`).

use std::collections::HashMap;

use serde_json::Value;

/// One element a ref stands for.
#[derive(Clone, Debug, PartialEq)]
pub struct RefNode {
    pub backend: i64,
    pub role: String,
    pub name: String,
}

/// The refs of the last snapshot, and the document they belong to. Held under
/// `AgentTab::lock`, so a read and an action see the same ones.
#[derive(Default, Debug)]
pub struct Refs {
    /// The page target the snapshot was of.
    pub target: String,
    /// Its main frame's loader then: another one is another document.
    pub loader: String,
    /// `e1` is `nodes[0]`.
    pub nodes: Vec<RefNode>,
    /// Whether a snapshot has been taken since the server started.
    pub taken: bool,
}

/// An outline and the refs it hands out, in order.
pub struct Snapshot {
    pub title: String,
    pub text: String,
    pub refs: Vec<RefNode>,
}

/// A control: it gets a ref.
const INTERACTIVE: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "tab",
    "switch",
    "slider",
    "spinbutton",
    "treeitem",
    "DisclosureTriangle",
    "PopUpButton",
    "ColorWell",
    "Date",
    "DateTime",
    "InputTime",
];

/// Wrappers whose content is lifted into their parent.
const TRANSPARENT: &[&str] = &[
    "none",
    "generic",
    "presentation",
    "RootWebArea",
    "WebArea",
    "LabelText",
    "Legend",
    "Section",
    "strong",
    "emphasis",
    "Abbr",
    "mark",
    "code",
    "time",
    "subscript",
    "superscript",
    "Ruby",
    "insertion",
    "deletion",
    "Pre",
    "Canvas",
];

/// Never shown, nor their content.
const SKIPPED: &[&str] = &["InlineTextBox", "LineBreak", "ListMarker", "MenuListPopup"];

/// Role names a model knows better.
fn label(role: &str) -> &str {
    match role {
        "image" => "img",
        "DisclosureTriangle" => "summary",
        "PopUpButton" => "combobox",
        "Iframe" | "IframePresentational" => "iframe",
        "ColorWell" => "color",
        "Date" => "date",
        "DateTime" => "datetime",
        "InputTime" => "time",
        other => other,
    }
}

const NAME_CAP: usize = 150;
const TEXT_CAP: usize = 500;
const VALUE_CAP: usize = 100;
const HREF_CAP: usize = 80;
const OPTIONS_SHOWN: usize = 15;
const MAX_INDENT: usize = 20;

enum Item {
    Text(String),
    Line(Line),
}

struct Line {
    head: String,
    /// Nothing but its role: a container another line can be folded into.
    plain: bool,
    /// Its accessible name, for saying text once.
    name: String,
    has_ref: bool,
    inline: Option<String>,
    children: Vec<Item>,
}

impl Line {
    fn leaf(&self) -> bool {
        self.inline.is_none() && self.children.is_empty()
    }
}

struct Walk<'a> {
    by_id: HashMap<&'a str, &'a Value>,
    origin: String,
    refs: Vec<RefNode>,
}

/// `s` with its whitespace collapsed.
fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn norm(s: &str) -> String {
    squash(s).to_lowercase()
}

fn cap(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let cut: String = s.chars().take(n).collect();
    format!("{}…", cut.trim_end())
}

fn quoted(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn prop<'v>(node: &'v Value, name: &str) -> Option<&'v Value> {
    node["properties"].as_array()?.iter().find(|p| p["name"] == name).map(|p| &p["value"]["value"])
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true",
        _ => false,
    }
}

/// The URL's origin (`scheme://host[:port]`), or "".
fn origin(url: &str) -> String {
    reqwest::Url::parse(url).ok().map(|u| u.origin().ascii_serialization()).filter(|o| o != "null").unwrap_or_default()
}

impl Walk<'_> {
    /// A link's target, short: a path on this site, host and path elsewhere.
    fn href(&self, url: &str) -> Option<String> {
        if url.is_empty() || url.starts_with("javascript:") {
            return None;
        }
        let short = match url.strip_prefix(&self.origin) {
            Some(rest) if !self.origin.is_empty() && (rest.is_empty() || rest.starts_with(['/', '?', '#'])) => {
                if rest.is_empty() { "/".to_string() } else { rest.to_string() }
            }
            _ => url.trim_start_matches("https://").to_string(),
        };
        Some(cap(&short, HREF_CAP))
    }

    fn children(&mut self, node: &Value) -> Vec<Item> {
        let mut items = Vec::new();
        for id in node["childIds"].as_array().into_iter().flatten() {
            if let Some(child) = id.as_str().and_then(|id| self.by_id.get(id).copied()) {
                items.extend(self.node(child));
            }
        }
        tidy(items)
    }

    fn node(&mut self, node: &Value) -> Vec<Item> {
        let role = node["role"]["value"].as_str().unwrap_or_default();
        if SKIPPED.contains(&role) {
            return Vec::new();
        }
        if node["ignored"].as_bool().unwrap_or(false) {
            return self.children(node);
        }
        let name = squash(node["name"]["value"].as_str().unwrap_or_default());
        if role == "StaticText" {
            return if name.chars().any(char::is_alphanumeric) { vec![Item::Text(name)] } else { Vec::new() };
        }
        let backend = node["backendDOMNodeId"].as_i64();
        let focusable = truthy(prop(node, "focusable"));
        let control = backend.is_some()
            && (INTERACTIVE.contains(&role)
                || (focusable && !name.is_empty() && !matches!(role, "RootWebArea" | "WebArea" | "Iframe" | "IframePresentational")));
        // A focusable wrapper (`tabindex`, `onclick`) is the control its text names.
        let focus_wrapper = backend.is_some() && focusable && role == "generic" && name.is_empty() && !truthy(prop(node, "editable"));
        let transparent = (TRANSPARENT.contains(&role) && !focus_wrapper && !control)
            || (matches!(role, "group" | "region" | "Section") && name.is_empty());
        if transparent {
            return self.children(node);
        }

        let mut head = label(role).to_string();
        if !name.is_empty() {
            head.push(' ');
            head.push_str(&quoted(&cap(&name, NAME_CAP)));
        }
        let has_ref = control || focus_wrapper;
        if let Some(backend) = backend.filter(|_| has_ref) {
            self.refs.push(RefNode { backend, role: label(role).to_string(), name: cap(&name, NAME_CAP) });
            head.push_str(&format!(" [e{}]", self.refs.len()));
        }
        let attrs = self.attrs(node, role);
        let plain = name.is_empty() && !has_ref && attrs.is_empty();
        head.push_str(&attrs);
        if role == "link"
            && let Some(href) = prop(node, "url").and_then(Value::as_str).and_then(|u| self.href(u))
        {
            head.push_str(&format!(" → {href}"));
        }

        // A field's text is its value; a select's options are on its line.
        let fields = ["combobox", "PopUpButton", "textbox", "searchbox", "spinbutton"];
        let mut items = if fields.contains(&role) { Vec::new() } else { self.children(node) };
        let said = norm(&name);
        if !said.is_empty() {
            items.retain(|item| match item {
                Item::Text(t) => !said.contains(&norm(t)),
                Item::Line(l) => !(l.leaf() && !l.has_ref && norm(&l.name) == said),
            });
        }
        let mut line = Line { head, plain, name, has_ref, inline: None, children: Vec::new() };
        match items.len() {
            0 if line.plain && !matches!(role, "separator") => return Vec::new(),
            0 => {}
            1 if matches!(items[0], Item::Text(_)) => {
                let Some(Item::Text(t)) = items.pop() else { unreachable!() };
                line.inline = Some(cap(&t, TEXT_CAP));
            }
            1 if line.plain => {
                let Some(Item::Line(child)) = items.pop() else { unreachable!() };
                line.head = format!("{} > {}", line.head, child.head);
                line.plain = child.plain;
                line.name = child.name;
                line.has_ref = child.has_ref;
                line.inline = child.inline;
                line.children = child.children;
            }
            _ if role == "row" && line.plain && items.iter().all(cell_like) => {
                let cells: Vec<String> = items
                    .iter()
                    .map(|i| match i {
                        Item::Line(l) if !l.name.is_empty() => l.name.clone(),
                        Item::Line(l) => l.inline.clone().unwrap_or_default(),
                        Item::Text(t) => t.clone(),
                    })
                    .collect();
                line.inline = Some(cap(&cells.join(" | "), TEXT_CAP));
            }
            _ => line.children = items,
        }
        vec![Item::Line(line)]
    }

    /// Value and state, as words after the name.
    fn attrs(&self, node: &Value, role: &str) -> String {
        let mut out = String::new();
        if role == "heading"
            && let Some(level) = prop(node, "level").and_then(Value::as_i64)
        {
            out.push_str(&format!(" level={level}"));
        }
        let value = squash(node["value"]["value"].as_str().unwrap_or_default());
        let valued = matches!(role, "textbox" | "searchbox" | "combobox" | "PopUpButton" | "spinbutton" | "slider" | "Date" | "DateTime" | "InputTime" | "ColorWell");
        if valued && !value.is_empty() {
            out.push_str(&format!(" value={}", quoted(&cap(&value, VALUE_CAP))));
        }
        match prop(node, "checked").and_then(Value::as_str) {
            Some("true") => out.push_str(" checked"),
            Some("mixed") => out.push_str(" mixed"),
            _ => {}
        }
        if truthy(prop(node, "pressed")) {
            out.push_str(" pressed");
        }
        match prop(node, "expanded").filter(|_| !matches!(role, "combobox" | "PopUpButton")) {
            Some(Value::Bool(true)) => out.push_str(" expanded"),
            Some(Value::Bool(false)) => out.push_str(" collapsed"),
            _ => {}
        }
        if truthy(prop(node, "selected")) && !matches!(role, "option") {
            out.push_str(" selected");
        }
        if truthy(prop(node, "disabled")) {
            out.push_str(" disabled");
        }
        if truthy(prop(node, "required")) {
            out.push_str(" required");
        }
        if truthy(prop(node, "readonly")) && valued {
            out.push_str(" readonly");
        }
        if prop(node, "invalid").and_then(Value::as_str).is_some_and(|v| v != "false") {
            out.push_str(" invalid");
        }
        if matches!(role, "combobox" | "PopUpButton") {
            let options = self.options(node);
            if !options.is_empty() {
                let more = options.len().saturating_sub(OPTIONS_SHOWN);
                let shown: Vec<String> = options.into_iter().take(OPTIONS_SHOWN).map(|o| cap(&o, 60)).collect();
                out.push_str(&format!(" options: {}", shown.join(" | ")));
                if more > 0 {
                    out.push_str(&format!(" | …(+{more})"));
                }
            }
        }
        out
    }

    /// The names of the options under a select, in order.
    fn options(&self, node: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for id in node["childIds"].as_array().into_iter().flatten() {
            if let Some(child) = id.as_str().and_then(|id| self.by_id.get(id).copied()) {
                if child["role"]["value"] == "option" {
                    out.push(squash(child["name"]["value"].as_str().unwrap_or_default()));
                } else {
                    out.extend(self.options(child));
                }
            }
        }
        out
    }
}

fn cell_like(item: &Item) -> bool {
    match item {
        Item::Line(l) => {
            let role = l.head.split([' ', '>']).next().unwrap_or_default();
            matches!(role, "cell" | "gridcell" | "columnheader" | "rowheader") && !l.has_ref && l.children.is_empty()
        }
        Item::Text(_) => false,
    }
}

/// Text beside a line that names it is said once (a label beside its field),
/// then neighbouring text joined.
fn tidy(items: Vec<Item>) -> Vec<Item> {
    let names: Vec<Option<String>> =
        items.iter().map(|i| if let Item::Line(l) = i { Some(norm(&l.name)).filter(|n| !n.is_empty()) } else { None }).collect();
    let mut out: Vec<Item> = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if let Item::Text(t) = &item {
            let t = norm(t);
            let beside = |j: Option<usize>| j.and_then(|j| names.get(j)).and_then(|n| n.as_ref()).is_some_and(|n| *n == t);
            if beside(i.checked_sub(1)) || beside(Some(i + 1)) {
                continue;
            }
        }
        match (out.last_mut(), item) {
            (Some(Item::Text(prev)), Item::Text(t)) => {
                prev.push(' ');
                prev.push_str(&t);
            }
            (_, item) => out.push(item),
        }
    }
    out
}

fn print(items: &[Item], depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth.min(MAX_INDENT));
    for item in items {
        match item {
            Item::Text(t) => out.push_str(&format!("{indent}- text: {}\n", cap(t, TEXT_CAP))),
            Item::Line(l) => {
                out.push_str(&format!("{indent}- {}", l.head));
                if let Some(inline) = &l.inline {
                    out.push_str(&format!(": {inline}"));
                } else if !l.children.is_empty() {
                    out.push(':');
                }
                out.push('\n');
                print(&l.children, depth + 1, out);
            }
        }
    }
}

/// The outline of `nodes` (`getFullAXTree`'s) from the node for DOM node
/// `root` (the whole document when `None`), links shortened against `url`.
pub fn outline(nodes: &[Value], root: Option<i64>, url: &str) -> Result<Snapshot, String> {
    let by_id: HashMap<&str, &Value> = nodes.iter().filter_map(|n| Some((n["nodeId"].as_str()?, n))).collect();
    let top = nodes.iter().find(|n| n["parentId"].as_str().is_none_or(|p| !by_id.contains_key(p)));
    let start = match root {
        None => top,
        Some(backend) => nodes.iter().find(|n| n["backendDOMNodeId"].as_i64() == Some(backend)),
    };
    let Some(start) = start else {
        return Err(if root.is_some() { "that element isn't in the accessibility tree".into() } else { "the page has no accessibility tree".into() });
    };
    let title = top.map(|t| squash(t["name"]["value"].as_str().unwrap_or_default())).unwrap_or_default();
    let mut walk = Walk { by_id, origin: origin(url), refs: Vec::new() };
    let items = walk.node(start);
    let mut text = String::new();
    print(&items, 0, &mut text);
    Ok(Snapshot { title, text: text.trim_end().to_string(), refs: walk.refs })
}

/// `max_chars` of an outline from `offset`, cut at a line, saying what is left.
pub fn window(text: &str, max_chars: usize, offset: usize) -> String {
    let total = text.chars().count();
    if offset > 0 && offset >= total {
        return format!("[offset {offset} is past the end — the outline is {total} chars]");
    }
    let rest: String = text.chars().skip(offset).collect();
    let mut part: String = rest.chars().take(max_chars).collect();
    let mut end = offset + part.chars().count();
    if end < total
        && let Some(cut) = part.rfind('\n')
    {
        part.truncate(cut);
        end = offset + part.chars().count() + 1;
    }
    let mut out = if offset > 0 { format!("[outline chars {offset}–{end} of {total}]\n{part}") } else { part };
    if end < total {
        out.push_str(&format!(
            "\n… [outline cut: {} more chars — `--offset {end}` for the rest, or `--selector <css>` to outline one part]",
            total - end
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Accessibility.getFullAXTree` of a sign-up form, recorded from Chrome 159.
    fn form() -> Vec<Value> {
        let tree: Value = serde_json::from_str(include_str!("../../tests/fixtures/ax_form.json")).unwrap();
        tree["nodes"].as_array().unwrap().clone()
    }

    #[test]
    fn a_page_is_an_outline_with_a_ref_on_every_control() {
        let shot = outline(&form(), None, "http://127.0.0.1:18745/index.html").unwrap();
        assert_eq!(shot.title, "Volunteer sign-up");
        let expected = r#"- banner > navigation:
  - link "Home" [e1] → /
  - link "About us" [e2] → /about.html
  - link "Elsewhere" [e3] → example.com/elsewhere?x=1
- main:
  - heading "Volunteer sign-up" level=1
  - paragraph: Fill in the form below to join the river clean-up on Saturday. We meet at the boathouse.
  - form:
    - textbox "Full name" [e4] required
    - textbox "Email" [e5]
    - combobox "Shift" [e6] value="Afternoon (1–5)" options: Morning (8–12) | Afternoon (1–5) | All day
    - group "T-shirt size":
      - radio "Small" [e7]
      - radio "Medium" [e8] checked
    - checkbox "Send me news" [e9]
    - textbox "Notes" [e10]
    - button "Sign me up" [e11]
    - button "Save draft" [e12] disabled
  - summary "What to bring" [e13] collapsed
  - table:
    - row: Day | Spots
    - row: Saturday | 12
  - img "Map of the river"
  - generic [e14]: Custom clickable
- contentinfo > paragraph: © 2026 River Friends"#;
        assert_eq!(shot.text, expected, "\n{}", shot.text);
        assert_eq!(shot.refs.len(), 14);
        assert_eq!(shot.refs[3], RefNode { backend: 98, role: "textbox".into(), name: "Full name".into() });
        assert_eq!(shot.refs[10], RefNode { backend: 136, role: "button".into(), name: "Sign me up".into() });
        assert_eq!(shot.refs[13].backend, 191);
    }

    #[test]
    fn a_part_of_the_page_is_outlined_alone() {
        // The <form> (backend node 97): its controls numbered from e1.
        let shot = outline(&form(), Some(97), "http://127.0.0.1:18745/index.html").unwrap();
        assert!(shot.text.starts_with("- form:\n  - textbox \"Full name\" [e1] required\n"), "{}", shot.text);
        assert_eq!(shot.refs.len(), 9);
        assert_eq!(shot.refs[0].backend, 98);
        assert!(outline(&form(), Some(424242), "").is_err());
    }

    #[test]
    fn a_long_outline_is_cut_at_a_line() {
        let text = (0..10).map(|i| format!("- line {i}")).collect::<Vec<_>>().join("\n");
        let first = window(&text, 20, 0);
        assert!(first.starts_with("- line 0\n- line 1\n… [outline cut:"), "{first}");
        let at = first.split("--offset ").nth(1).unwrap().split('`').next().unwrap().parse::<usize>().unwrap();
        let next = window(&text, 20, at);
        assert!(next.starts_with(&format!("[outline chars {at}–")) && next.contains("- line 2\n- line 3"), "{next}");
        assert_eq!(window(&text, 10_000, 0), text);
        assert!(window(&text, 10, 10_000).starts_with("[offset 10000 is past the end"));
    }
}
