use std::sync::Arc;

use handlebars::{
    Context as HandlebarsContext, Handlebars, Helper, HelperResult, Output, RenderContext,
    Renderable, StringOutput,
};
use serde::Serialize;

use crate::error::{Context, Message, Result};

/// A compiled template.
#[derive(Clone, Debug)]
pub(crate) struct Template {
    handlebars: Arc<Handlebars<'static>>,
    template: handlebars::Template,
}

impl Template {
    /// Render the current template.
    pub(crate) fn render<T>(&self, data: &T) -> Result<String>
    where
        T: Serialize,
    {
        let ctx = HandlebarsContext::wraps(data).context(Message::RenderingTemplate)?;
        let mut render_context = RenderContext::new(None);
        let mut out = StringOutput::new();
        self.template
            .render(&self.handlebars, &ctx, &mut render_context, &mut out)
            .context(Message::RenderingTemplate)?;
        out.into_string().context(Message::DecodingTemplate)
    }
}

/// Templating system.
pub(crate) struct Templating {
    handlebars: Arc<Handlebars<'static>>,
}

impl Templating {
    /// Set up a new templating engine.
    pub(crate) fn new() -> Result<Templating> {
        let mut handlebars = Handlebars::new();
        handlebars.register_helper("dash_escape", Box::new(dash_escape));
        handlebars.register_helper("literal", Box::new(literal));

        Ok(Templating {
            handlebars: Arc::new(handlebars),
        })
    }

    /// Compile the template.
    pub(crate) fn compile(&self, source: &str) -> Result<Template> {
        let template =
            handlebars::Template::compile(source).context(Message::CompilingTemplate)?;

        Ok(Template {
            handlebars: self.handlebars.clone(),
            template,
        })
    }
}

fn dash_escape(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &HandlebarsContext,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let param = h.param(0).and_then(|v| v.value().as_str()).unwrap_or("");
    out.write(param.replace('-', "--").as_ref())?;
    Ok(())
}

fn literal(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &HandlebarsContext,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let param = h.param(0).and_then(|v| v.value().as_str()).unwrap_or("");
    out.write(param)?;
    Ok(())
}
