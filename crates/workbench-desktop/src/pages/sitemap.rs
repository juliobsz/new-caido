//! Browse stored exchanges by host and path.
use super::{
    PageId,
    history::inspect::{Results, ensure_traffic, traffic_error},
};
use crate::{
    state::AppState,
    widgets::{
        empty_state, exchange_table::collection_menu, page_header, status_color_name, text_color,
    },
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Icon, Sizable, StyledExt, h_flex, h_resizable,
    input::{Input, InputState},
    list::ListItem,
    menu::PopupMenuItem,
    resizable_panel,
    tree::{TreeEvent, TreeItem, TreeState, tree},
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    rc::Rc,
    sync::Arc,
};
use workbench_core::{ExchangeSummary, ScopeLabel};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| SitemapPage::new(window, cx)).into()
}

#[derive(Default)]
struct Branch {
    children: BTreeMap<String, Branch>,
    rows: Vec<Arc<ExchangeSummary>>,
}
type Nodes = HashMap<SharedString, Vec<Arc<ExchangeSummary>>>;

fn build_tree(
    rows: &[Arc<ExchangeSummary>],
    filter: &str,
    expanded: &HashSet<SharedString>,
) -> (Vec<TreeItem>, Nodes) {
    let mut roots = BTreeMap::<String, Branch>::new();
    for row in rows {
        if !filter.is_empty()
            && !format!("{}{}", row.authority, row.path)
                .to_lowercase()
                .contains(filter)
        {
            continue;
        }
        let mut branch = roots.entry(row.authority.clone()).or_default();
        branch.rows.push(row.clone());
        let path = row.path.split(['?', '#']).next().unwrap_or_default();
        // Keep pathological paths bounded; the final node holds the remainder.
        for segment in path.strip_prefix('/').unwrap_or(path).splitn(48, '/') {
            branch = branch.children.entry(format!("/{segment}")).or_default();
            branch.rows.push(row.clone());
        }
    }
    fn flatten(
        nodes: &mut Nodes,
        children: BTreeMap<String, Branch>,
        parent: &str,
        expanded: &HashSet<SharedString>,
        filtering: bool,
    ) -> Vec<TreeItem> {
        children
            .into_iter()
            .map(|(label, branch)| {
                let id = SharedString::from(format!("{parent}{label}"));
                let child_items = flatten(nodes, branch.children, &id, expanded, filtering);
                let open = filtering || expanded.contains(&id);
                nodes.insert(id.clone(), branch.rows);
                TreeItem::new(id, label)
                    .children(child_items)
                    .expanded(open)
            })
            .collect()
    }
    let mut nodes = Nodes::new();
    let items = flatten(&mut nodes, roots, "", expanded, !filter.is_empty());
    (items, nodes)
}

pub struct SitemapPage {
    state: Entity<AppState>,
    pub(crate) tree: Entity<TreeState>,
    nodes: Rc<Nodes>,
    expanded: HashSet<SharedString>,
    pub(crate) filter: Entity<InputState>,
    pub(crate) results: Results,
    epoch: u64,
    filter_seen: String,
    version: Option<u64>,
    selected: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}
impl SitemapPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter hosts and paths…"));
        let tree = cx.new(|cx| TreeState::new(cx));
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.observe(&tree, |_, _, cx| cx.notify()),
            cx.subscribe(&tree, |this, _, event: &TreeEvent, _| match event {
                TreeEvent::Expanded(id) => {
                    this.expanded.insert(id.clone());
                }
                TreeEvent::Collapsed(id) => {
                    this.expanded.remove(id);
                }
            }),
            cx.observe(&filter, |this, input, cx| {
                if input.read(cx).value().as_ref() != this.filter_seen {
                    this.version = None;
                    cx.notify();
                }
            }),
        ];
        Self {
            state,
            filter,
            tree,
            nodes: Default::default(),
            expanded: Default::default(),
            epoch: 0,
            filter_seen: String::new(),
            version: None,
            selected: None,
            results: Results::new(false, window, cx),
            _subscriptions: subscriptions,
        }
    }
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let epoch = self.state.read(cx).project_epoch;
        if epoch != self.epoch {
            self.version = None;
            self.selected = None;
            self.expanded.clear();
            self.epoch = epoch;
            self.filter.update(cx, |i, cx| i.set_value("", window, cx));
        }
        let traffic = &self.state.read(cx).traffic;
        let rebuild = self.version != Some(traffic.revision);
        if rebuild {
            self.filter_seen = self.filter.read(cx).value().to_string();
            let filter = self.filter_seen.trim().to_lowercase();
            if self.nodes.is_empty()
                && let Some(first) = traffic.rows.first()
            {
                self.expanded.insert(first.authority.clone().into());
            }
            let (items, nodes) = build_tree(&traffic.rows, &filter, &self.expanded);
            let selected = self
                .selected
                .clone()
                .filter(|id| nodes.contains_key(id))
                .or_else(|| {
                    traffic
                        .rows
                        .first()
                        .map(|r| SharedString::from(r.authority.clone()))
                        .filter(|id| nodes.contains_key(id))
                })
                .or_else(|| items.first().map(|item| item.id.clone()));
            self.version = Some(traffic.revision);
            self.nodes = Rc::new(nodes);
            self.tree.update(cx, |tree, cx| {
                tree.set_items(items, cx);
                let index = selected.as_ref().and_then(|id| {
                    let mut key = id.as_ref();
                    loop {
                        if let Some(ix) = tree.index_of(&SharedString::from(key.to_owned())) {
                            return Some(ix);
                        }
                        key = key.rsplit_once('/')?.0;
                    }
                });
                tree.set_selected_index(index, cx);
            });
        }
        let selected = self
            .tree
            .read(cx)
            .selected_item()
            .map(|item| item.id.clone());
        if rebuild || selected != self.selected {
            let rows = selected
                .as_ref()
                .and_then(|id| self.nodes.get(id))
                .cloned()
                .unwrap_or_default();
            self.results.set(rows, selected != self.selected, cx);
            self.selected = selected;
        }
    }
    fn tree_panel(&self, cx: &App) -> Div {
        let nodes = self.nodes.clone();
        let context = nodes.clone();
        let tree = tree(&self.tree, move |i, entry, _, _, cx| {
            let item = entry.item();
            let rows = &nodes[&item.id];
            let status = rows[0].status_code;
            let scope = AppState::global(cx)
                .read(cx)
                .active_scope_rules()
                .map(|r| r.classify(&rows[0].authority, "/"))
                .unwrap_or(ScopeLabel::Unlabelled);
            let theme = cx.theme();
            ListItem::new(("node", i)).child(
                h_flex()
                    .h_7()
                    .w_full()
                    .gap_1p5()
                    .pl(px(12. * entry.depth() as f32))
                    .text_xs()
                    .child(div().w_4().when(entry.is_folder(), |d| {
                        d.child(
                            Icon::new(if entry.is_expanded() {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .xsmall(),
                        )
                    }))
                    .child(
                        div()
                            .size(px(6.))
                            .rounded_full()
                            .bg(text_color(status_color_name(status), cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(entry.is_root(), |d| d.font_semibold())
                            .when(!entry.is_root(), |d| {
                                d.font_family(theme.mono_font_family.clone())
                            })
                            .child(item.label.clone()),
                    )
                    .when(entry.is_root(), |d| {
                        d.child(
                            div()
                                .text_color(match scope {
                                    ScopeLabel::In => theme.success,
                                    ScopeLabel::Out => theme.danger,
                                    _ => theme.muted_foreground,
                                })
                                .child(scope.short()),
                        )
                    })
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(rows.len().to_string()),
                    ),
            )
        })
        .context_menu(move |_, entry, menu, _, cx| {
            let key = &entry.item().id;
            let row = &context[key][0];
            let id = row.id;
            let url = format!(
                "{}://{key}",
                row.scheme
                    .as_deref()
                    .unwrap_or(if row.authority.ends_with(":443") {
                        "https"
                    } else {
                        "http"
                    })
            );
            let menu = collection_menu(menu, id, cx);
            menu.item(PopupMenuItem::new("Copy URL").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(url.clone()))
            }))
        });
        let content = if self.nodes.is_empty() {
            div()
                .p_3()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(if self.state.read(cx).traffic.loading {
                    "Loading hosts…"
                } else {
                    "No matching hosts."
                })
        } else {
            div().flex_1().min_h_0().child(tree)
        };
        v_flex()
            .size_full()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .p_2()
                    .child(Input::new(&self.filter).small().cleanable(true)),
            )
            .child(content)
    }
}
impl Render for SitemapPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ensure_traffic(&self.state, cx);
        self.sync(window, cx);
        let meta = PageId::Sitemap.meta();
        let s = self.state.read(cx);
        let page = v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .children(traffic_error(&self.state, cx));
        if !s.project_open() {
            return page.child(div().flex_1().child(empty_state(
                meta.icon,
                "No project open",
                "Open a project to browse its sitemap.",
                cx,
            )));
        }
        page.child(
            h_resizable("sitemap")
                .child(resizable_panel().size(px(295.)).child(self.tree_panel(cx)))
                .child(resizable_panel().child(self.results.render(window, cx))),
        )
    }
}
