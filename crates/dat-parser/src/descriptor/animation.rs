//! Loss-aware serialized FigaTree and FObj descriptors backed by `tgg-hsd`.
//!
//! This module retains borrowed packed FObj slices and archive-local provenance
//! for `HsdJointPoseEvaluator`, delegating binary parsing and relocation checks
//! to [`tgg_hsd::hsd::anim::FigaTree`].

use crate::{DatFile, DatPointerError};
use tgg_hsd::hsd::anim::{
    FigaTree, FigaTreeError, FigaTreeLimits, MAX_FIGA_NODES, MAX_FIGA_TRACKS as HSD_MAX_FIGA_TRACKS,
};
use thiserror::Error;

pub const FIGA_TREE_SIZE: usize = 0x14;
pub const FIGA_TRACK_SIZE: usize = 0x0c;
pub const MAX_FIGA_COUNT_LIST_ENTRIES: usize = MAX_FIGA_NODES;
pub const MAX_FIGA_TRACKS: usize = HSD_MAX_FIGA_TRACKS;

#[derive(Clone, Copy, Debug)]
pub struct RawFigaTreeLimits {
    pub max_count_list_entries: usize,
    pub max_tracks: usize,
}

impl Default for RawFigaTreeLimits {
    fn default() -> Self {
        Self {
            max_count_list_entries: MAX_FIGA_COUNT_LIST_ENTRIES,
            max_tracks: MAX_FIGA_TRACKS,
        }
    }
}

/// One serialized FigaTree rooted at an archive-local data-section offset.
#[derive(Debug)]
pub struct RawFigaTree<'a> {
    pub source_offset: u32,
    pub tree_type: u32,
    pub flags: u32,
    pub end_frame: f32,
    pub nodes_offset: u32,
    pub tracks_offset: u32,
    /// Signed serialized per-part counts, excluding the `-1` terminator.
    pub track_counts: Vec<i8>,
    pub tracks: Vec<RawFObjTrack<'a>>,
}

/// One serialized FObj descriptor and its exact bounded packed stream.
#[derive(Clone, Copy, Debug)]
pub struct RawFObjTrack<'a> {
    pub count_list_ordinal: usize,
    pub descriptor_offset: u32,
    pub packed_data_offset: u32,
    pub length: u16,
    pub start_frame: u16,
    pub object_type: u8,
    pub frac_value: u8,
    pub frac_slope: u8,
    pub reserved: u8,
    pub packed_data: &'a [u8],
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum RawFigaTreeError {
    #[error("FigaTree data is out of bounds")]
    OutOfBounds,
    #[error("FigaTree pointer at data offset {field_offset:#x} is invalid: {source}")]
    InvalidPointer {
        field_offset: u32,
        #[source]
        source: DatPointerError,
    },
    #[error("FigaTree track-count list is unterminated")]
    UnterminatedTrackCounts,
    #[error(
        "FigaTree count-list ordinal {count_list_ordinal} has unsupported negative track count {value}"
    )]
    NegativeTrackCount {
        count_list_ordinal: usize,
        value: i8,
    },
    #[error("FigaTree exceeds the {resource} budget of {limit}")]
    ResourceLimit {
        resource: &'static str,
        limit: usize,
    },
}

impl From<FigaTreeError> for RawFigaTreeError {
    fn from(error: FigaTreeError) -> Self {
        match error {
            FigaTreeError::OutOfBounds => Self::OutOfBounds,
            FigaTreeError::Pointer { offset, source } => Self::InvalidPointer {
                field_offset: offset,
                source,
            },
            FigaTreeError::UnterminatedNodeList => Self::UnterminatedTrackCounts,
            FigaTreeError::InvalidNodeCount { index, value } => Self::NegativeTrackCount {
                count_list_ordinal: index,
                value,
            },
            FigaTreeError::LimitExceeded { kind, limit } => Self::ResourceLimit {
                resource: kind,
                limit,
            },
            _ => Self::OutOfBounds,
        }
    }
}

impl<'a> RawFigaTree<'a> {
    pub fn parse(dat: &'a DatFile, source_offset: u32) -> Result<Self, RawFigaTreeError> {
        Self::parse_with_limits(dat, source_offset, RawFigaTreeLimits::default())
    }

    pub fn parse_with_limits(
        dat: &'a DatFile,
        source_offset: u32,
        limits: RawFigaTreeLimits,
    ) -> Result<Self, RawFigaTreeError> {
        let parsed = FigaTree::parse_with_limits(
            dat,
            source_offset,
            FigaTreeLimits {
                max_nodes: limits.max_count_list_entries,
                max_tracks: limits.max_tracks,
            },
        )?;
        let tracks = parsed
            .tracks
            .into_iter()
            .map(|track| {
                let packed_data = track
                    .packed_data(dat)
                    .ok_or(RawFigaTreeError::OutOfBounds)?;
                Ok(RawFObjTrack {
                    count_list_ordinal: track.node_index,
                    descriptor_offset: track.descriptor_offset,
                    packed_data_offset: track.packed_data_offset,
                    length: track.length,
                    start_frame: track.start_frame,
                    object_type: track.track_type,
                    frac_value: track.frac_value,
                    frac_slope: track.frac_slope,
                    reserved: track.reserved,
                    packed_data,
                })
            })
            .collect::<Result<Vec<_>, RawFigaTreeError>>()?;
        Ok(Self {
            source_offset: parsed.offset,
            tree_type: parsed.tree_type,
            flags: parsed.flags,
            end_frame: parsed.end_frame,
            nodes_offset: parsed.nodes_offset,
            tracks_offset: parsed.tracks_offset,
            track_counts: parsed.track_counts.into_iter().map(|c| c as i8).collect(),
            tracks,
        })
    }
}
