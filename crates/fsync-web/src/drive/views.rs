//! Built-in Drive projections. Both clients run the same source. A published
//! view only supplies encrypted pages, never executable code.
use fsync_client::{
    Error, SpaceId,
    views::{ViewDef, ViewQuery, ViewRead, ViewSource, ViewValue},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Drive;

mod by_size;
mod by_type;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Preset {
    Type,
    Size,
}

impl Preset {
    fn definition(self) -> ViewDef {
        match self {
            Self::Type => ViewDef::custom(
                "drive.by-type",
                1,
                2,
                include_bytes!("views/by_type.rs"),
                by_type::project,
            ),
            Self::Size => ViewDef::custom(
                "drive.by-size",
                1,
                3,
                include_bytes!("views/by_size.rs"),
                by_size::project,
            ),
        }
    }
}

impl Drive {
    pub(super) async fn view_index(
        &self,
        space: SpaceId,
        mode: Preset,
        group: Option<String>,
        verify: bool,
        after: Option<String>,
    ) -> Result<Value, Error> {
        let index = self.space(space).await?.define_view(mode.definition())?;
        let page = index
            .query(ViewQuery {
                prefix: group.into_iter().map(ViewValue::Text).collect(),
                limit: 32,
                read: if verify {
                    ViewRead::Verify
                } else {
                    ViewRead::PreferPublished
                },
                after: after
                    .map(hex::decode)
                    .transpose()
                    .map_err(|_| Error::InvalidArgument("Invalid index cursor.".into()))?,
                ..ViewQuery::default()
            })
            .await?;
        let source = match page.source {
            ViewSource::Local => "local",
            ViewSource::Published => "published",
            ViewSource::Verified => "verified",
            ViewSource::Outdated => "outdated",
            ViewSource::Incompatible => "incompatible",
            ViewSource::Rebuilt => "rebuilt",
        };
        let mut rows = Vec::with_capacity(page.rows.len());
        for row in page.rows {
            let Some(ViewValue::Text(group)) = row.key.first() else {
                return Err(Error::Protocol("Invalid index group.".into()));
            };
            rows.push(json!({
                "id":row.id, "name":row.name, "size":row.size, "media":row.media_type,
                "group":group, "version":row.version,
            }));
        }
        Ok(json!({
            "rows":rows, "matching":page.matching, "total":page.total, "source":source,
            "pages":page.pages, "next":page.next.map(hex::encode),
            "seq":page.seq, "publishedSeq":page.published_seq,
        }))
    }

    pub(super) async fn publish_index(&self, space: SpaceId, mode: Preset) -> Result<Value, Error> {
        let space = self.space(space).await?;
        let index = space.define_view(mode.definition())?;
        space.flush().await?;
        let publication = index.publish().await?;
        space.flush().await?;
        Ok(json!({
            "entries":publication.entries, "pages":publication.pages,
            "bytes":publication.bytes, "seq":publication.seq,
        }))
    }
}
