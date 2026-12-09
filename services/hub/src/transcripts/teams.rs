//! Teams part grouping and reconciliation for Graph/VTT and MCP imports.

use super::SourceAdapter;

pub(super) const ADAPTER: SourceAdapter = SourceAdapter {
    grouping_key: "case when lower(c.source) = 'teams' then 'teams' end",
    equivalent_source: "lower(f.source) = 'teams' and lower(c.source) = 'teams'",
    // The VTT adapter emits Unknown when MCP may omit the speaker.
    equivalent_speaker: "nullif(a.segment->>'speaker','Unknown') is not distinct from nullif(b.segment->>'speaker','Unknown')",
    content_hash: "source_vtt_sha256",
};
