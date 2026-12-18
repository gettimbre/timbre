//! Wire shapes of provider stations and generated playlists.

use crate::model_providers::{ProviderItemWire, provider_item_wire};
use serde::Serialize;
use timbre_kernel::providers::{Mix, MixSection};

/// One station or generated playlist.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MixWire {
    /// `"station"` (start it with the station route) or `"playlist"` (read
    /// it with the collection items route).
    pub mix: &'static str,
    /// Title, artwork and description; `kind` is always `"playlist"`.
    pub item: ProviderItemWire,
}

/// `GET /api/v1/providers/{provider}/mixes` response.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MixesWire {
    /// Entries in the provider's own order.
    pub mixes: Vec<MixWire>,
}

/// One provider's part of the feed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MixSectionWire {
    /// Provider id.
    pub provider: String,
    /// Provider display name.
    pub provider_name: String,
    /// `"ok"`, `"timed_out"`, `"failed"` or `"skipped"`.
    pub state: &'static str,
    /// Failure code or short reason when `state` is not `"ok"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Entries of this provider only.
    pub mixes: Vec<MixWire>,
}

/// `GET /api/v1/mixes` response.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MixFeedWire {
    /// One section per provider.
    pub sections: Vec<MixSectionWire>,
}

fn mix_wire(mix: Mix) -> MixWire {
    MixWire {
        mix: mix.kind.as_str(),
        item: provider_item_wire(mix.item),
    }
}

/// Convert one provider's mixes.
pub fn mixes_wire(mixes: Vec<Mix>) -> MixesWire {
    MixesWire {
        mixes: mixes.into_iter().map(mix_wire).collect(),
    }
}

/// Convert the cross-provider feed.
pub fn mix_feed_wire(sections: Vec<MixSection>) -> MixFeedWire {
    MixFeedWire {
        sections: sections
            .into_iter()
            .map(|s| MixSectionWire {
                provider: s.provider.as_str().to_owned(),
                provider_name: s.provider_name,
                state: s.state.as_str(),
                error: s.error,
                mixes: s.mixes.into_iter().map(mix_wire).collect(),
            })
            .collect(),
    }
}
