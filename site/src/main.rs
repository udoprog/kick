//! kick's site: what kick is for, and its manual rendered from `manual/` by
//! the trug-manual module and compiled in.

mod home;
mod manual;
mod route;

/// The site's own classes (`style/`), written by `trug build`.
#[path = "style.rs"]
mod class;

pub const GITHUB: &str = "https://github.com/udoprog/kick";

use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use yew::prelude::*;

use sockel_yew023::{BrandLogo, Button, ButtonVariant, Cluster, Gap, Justify};

use route::Route;

/// GitHub's logo, beside a label that already says GitHub.
fn github_logo() -> Html {
    html! {
        <BrandLogo
            src={class::Icon::GithubInvertocatBlack.url()}
            dark={class::Icon::GithubInvertocatWhite.url()}
            alt="" />
    }
}

fn current_route() -> Route {
    let hash = web_sys::window()
        .and_then(|w| w.location().hash().ok())
        .unwrap_or_default();
    Route::parse(&hash)
}

/// Names the page in the window's title and shows its anchor, else its top.
fn show(route: &Route) {
    let Some(window) = web_sys::window() else {
        return;
    };

    let document = window.document();

    if let Some(document) = &document {
        document.set_title(&route.title());
    }

    let target = route
        .anchor()
        .and_then(|id| document?.get_element_by_id(id));

    match target {
        Some(target) => target.scroll_into_view(),
        None => window.scroll_to_with_x_and_y(0.0, 0.0),
    }
}

#[function_component]
fn App() -> Html {
    let route = use_state(current_route);

    {
        let route = route.clone();

        use_effect_with((), move |()| {
            let listener = Closure::<dyn Fn()>::new(move || route.set(current_route()));
            let window = web_sys::window();

            if let Some(window) = &window {
                let _ = window.add_event_listener_with_callback(
                    "hashchange",
                    listener.as_ref().unchecked_ref(),
                );
            }

            move || {
                if let Some(window) = window {
                    let _ = window.remove_event_listener_with_callback(
                        "hashchange",
                        listener.as_ref().unchecked_ref(),
                    );
                }
            }
        });
    }

    use_effect_with((*route).clone(), show);

    let page = match &*route {
        Route::Home { .. } => html! { <home::Home /> },
        Route::Manual { page, .. } => html! {
            <div class={class::MANUAL}>
                <sockel_yew023::Manual manual={manual::manual()} route={AttrValue::from(page.clone())} />
            </div>
        },
    };

    let in_manual = matches!(&*route, Route::Manual { .. });

    html! {
        <>
            <header class={class::BAR}>
                <Cluster justify={Justify::Between} class={class::BAR_INNER}>
                    <a href="#/" class={class::BRAND}>{ "kick 🦶" }</a>
                    <Cluster tag="nav" gap={Gap::Loose}>
                        <a href="#/manual/" class={class::BAR_LINK}
                            aria-current={in_manual.then_some("page")}>{ "Manual" }</a>
                        <a href="#install" class={class::BAR_LINK}>{ "Install" }</a>
                        <Button variant={ButtonVariant::Bare} href={GITHUB} class={class::BAR_LINK}
                            icon={github_logo()}>{ "GitHub" }</Button>
                    </Cluster>
                </Cluster>
            </header>
            { page }
            <footer class={class::FOOTER}>
                <Cluster gap={Gap::Loose} justify={Justify::Center}>
                    <a href="#/manual/">{ "Manual" }</a>
                    <Button link=true href={GITHUB} icon={github_logo()}>{ "GitHub" }</Button>
                    <a href={format!("{GITHUB}/releases")}>{ "Releases" }</a>
                    <span>{ "MIT or Apache-2.0" }</span>
                </Cluster>
            </footer>
        </>
    }
}

fn main() {
    // Built before the first render, so a deep link's page is there when
    // it scrolls.
    let _ = manual::manual();
    yew::Renderer::<App>::new().render();
}
