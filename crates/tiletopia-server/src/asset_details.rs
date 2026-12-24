use std::collections::HashMap;

use reqwest::Url;
use uuid::Uuid;

use crate::db::{Database, parse_uuid};

pub(crate) const MOST_ATTRIBUTION_CHARS: usize = 2_000;

impl Database {
    pub(crate) async fn set_asset_attribution(
        &self,
        id: Uuid,
        attribution: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE assets SET attribution = ? WHERE id = ?")
            .bind(attribution)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn asset_attribution(&self, id: Uuid) -> Result<String, sqlx::Error> {
        sqlx::query_scalar("SELECT attribution FROM assets WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await
    }

    pub(crate) async fn asset_attributions(&self) -> Result<HashMap<Uuid, String>, sqlx::Error> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT id, attribution FROM assets WHERE attribution <> ''")
                .fetch_all(&self.pool)
                .await?;
        rows.into_iter()
            .map(|(id, attribution)| Ok((parse_uuid(&id)?, attribution)))
            .collect()
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

struct MarkdownLink<'a> {
    before: &'a str,
    text: &'a str,
    url: Url,
    after: &'a str,
}

fn first_web_link(markdown: &str) -> Option<MarkdownLink<'_>> {
    markdown.match_indices("](").find_map(|(middle, _)| {
        let start = markdown[..middle].rfind('[')?;
        let rest = &markdown[middle + 2..];
        let (address, after) = rest.split_once(')')?;
        let url = Url::parse(address)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))?;
        Some(MarkdownLink {
            before: &markdown[..start],
            text: &markdown[start + 1..middle],
            url,
            after,
        })
    })
}

pub(crate) fn attribution_html(markdown: &str) -> String {
    let mut html = String::new();
    let mut rest = markdown;
    while let Some(link) = first_web_link(rest) {
        html.push_str(&escape_html(link.before));
        html.push_str(&format!(
            "<a href=\"{}\" target=\"_blank\" rel=\"noopener\">{}</a>",
            escape_html(link.url.as_str()),
            escape_html(link.text)
        ));
        rest = link.after;
    }
    html.push_str(&escape_html(rest));
    html
}

#[cfg(test)]
mod tests {
    use super::attribution_html;

    #[test]
    fn attribution_links_become_anchors_and_everything_else_is_text() {
        for (markdown, html) in [
            ("© City & County", "© City &amp; County"),
            (
                "Data [NASA](https://nasa.gov/a?b=1&c=2) and [ESA](https://esa.int)",
                "Data <a href=\"https://nasa.gov/a?b=1&amp;c=2\" target=\"_blank\" rel=\"noopener\">NASA</a> and <a href=\"https://esa.int/\" target=\"_blank\" rel=\"noopener\">ESA</a>",
            ),
            (
                "<img src=x onerror=alert(1)>",
                "&lt;img src=x onerror=alert(1)&gt;",
            ),
            (
                "[click](javascript:alert(1))",
                "[click](javascript:alert(1))",
            ),
            (
                "[<b>x</b>](https://a.example/\"onclick=\"x)",
                "<a href=\"https://a.example/%22onclick=%22x\" target=\"_blank\" rel=\"noopener\">&lt;b&gt;x&lt;/b&gt;</a>",
            ),
        ] {
            assert_eq!(attribution_html(markdown), html);
        }
    }
}
