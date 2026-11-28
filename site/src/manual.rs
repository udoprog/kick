use yew::prelude::*;

use sockel::{Gap, NavItem, NavList, PageHead, SectionHead, Stack};

use crate::{GITHUB, class};

pub struct Page {
    pub route: &'static str,
    /// Relative to `manual/`.
    pub path: &'static str,
    pub title: &'static str,
    /// Whether the page's own markdown has its title as a heading.
    pub heading: bool,
    pub html: &'static str,
}

pub struct Group {
    pub title: &'static str,
    /// (route, label) of each chapter.
    pub items: &'static [(&'static str, &'static str)],
}

include!(concat!(env!("OUT_DIR"), "/manual.rs"));

pub fn find(route: &str) -> Option<&'static Page> {
    PAGES.iter().find(|page| page.route == route)
}

fn href(route: &str) -> String {
    format!("#/manual/{route}")
}

#[derive(Properties, PartialEq)]
pub struct ManualProps {
    pub route: AttrValue,
}

#[function_component]
pub fn Manual(props: &ManualProps) -> Html {
    let page = find(&props.route);

    let article = match page {
        Some(page) => html! {
            <>
                if !page.heading {
                    <PageHead title={html! { page.title }} />
                }
                <div class={class::MARKDOWN}>
                    { Html::from_html_unchecked(AttrValue::Static(page.html)) }
                </div>
                <a href={format!("{GITHUB}/blob/main/manual/{}", page.path)} class={class::MUTED}>
                    { "View this page on GitHub" }
                </a>
            </>
        },
        None => html! {
            <>
                <PageHead title={html! { "Page not found" }} />
                <p>
                    { "There is no such page in the manual. Start from " }
                    <a href={href("")}>{ "its contents" }</a>
                    { "." }
                </p>
            </>
        },
    };

    html! {
        <div class={class::MANUAL}>
            <aside class={class::MANUAL_NAV}>
                <Stack gap={Gap::Loose}>
                    <NavList label="The manual" value={props.route.clone()}
                        items={vec![NavItem::new("", "Contents").href(href(""))]} />
                    { for NAVIGATION.iter().map(|group| html! {
                        <Stack gap={Gap::Snug}>
                            <SectionHead title={html! { group.title }} class={sockel::class::LABEL} />
                            <NavList label={group.title} value={props.route.clone()}
                                items={group.items.iter().map(|(route, label)| {
                                    NavItem::new(*route, *label).href(href(route))
                                }).collect::<Vec<_>>()} />
                        </Stack>
                    }) }
                </Stack>
            </aside>
            <main class={class::MANUAL_PAGE}>
                <Stack gap={Gap::Loose}>{ article }</Stack>
            </main>
        </div>
    }
}
