//! The web for `jarvis search` / `jarvis read` (`research/`): `webSearch`,
//! `webRead`, `webReadMany`. The reads are mutations — one may drive the
//! browser, raise an approval and announce on a run. The caller's
//! conversation (`X-Jarvis-Conversation`) is the one a browser challenge is
//! handed to and a browse announced on.

use std::sync::Arc;

use async_graphql::{Context, Object, Result, SimpleObject};

use crate::research::{Research, search::Hit};

#[derive(Default)]
pub struct ResearchQuery;

#[Object]
impl ResearchQuery {
    /// Web search: Tavily or Brave with a key in the server's environment,
    /// else DuckDuckGo. Fails with every provider's reason when none answers.
    async fn web_search(
        &self,
        ctx: &Context<'_>,
        query: String,
        #[graphql(default = 8)] max_results: i32,
    ) -> Result<Vec<Hit>> {
        let research = ctx.data::<Arc<Research>>()?;
        Ok(research.search(&query, max_results.max(0) as usize).await?)
    }
}

#[derive(SimpleObject)]
pub struct WebPage {
    pub url: String,
    /// The window of its text, or the message saying why there is none.
    pub text: String,
}

#[derive(Default)]
pub struct ResearchMutation;

fn conversation(ctx: &Context<'_>) -> Option<String> {
    ctx.data::<super::RequestFrom>().ok().and_then(|f| f.conversation.clone())
}

#[Object]
impl ResearchMutation {
    /// A URL's text — a page's main content, a PDF's pages, a text body as
    /// it is — `maxChars` of it from `offset`. Never fails: a page that
    /// can't be read answers with why.
    #[allow(clippy::too_many_arguments)]
    async fn web_read(
        &self,
        ctx: &Context<'_>,
        url: String,
        #[graphql(default = 12_000)] max_chars: i32,
        #[graphql(default = 0)] offset: i32,
        #[graphql(default = false)] browser: bool,
        #[graphql(default = false)] fresh: bool,
    ) -> Result<String> {
        let research = ctx.data::<Arc<Research>>()?;
        Ok(research.read(&url, max_chars.into(), offset.into(), browser, fresh, conversation(ctx).as_deref()).await)
    }

    /// `webRead` for several URLs at once (repeats dropped), in their order.
    #[allow(clippy::too_many_arguments)]
    async fn web_read_many(
        &self,
        ctx: &Context<'_>,
        urls: Vec<String>,
        #[graphql(default = 12_000)] max_chars: i32,
        #[graphql(default = 0)] offset: i32,
        #[graphql(default = false)] browser: bool,
        #[graphql(default = false)] fresh: bool,
    ) -> Result<Vec<WebPage>> {
        let research = ctx.data::<Arc<Research>>()?;
        let pages = research.read_many(&urls, max_chars.into(), offset.into(), browser, fresh, conversation(ctx).as_deref()).await;
        Ok(pages.into_iter().map(|(url, text)| WebPage { url, text }).collect())
    }
}
