//! Electrical rule check (ERC) reports — topology errors vs advisory warnings.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErcSeverity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErcViolation {
    pub code: String,
    pub severity: ErcSeverity,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Navigate to symbol in native editor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin_name: Option<String>,
}

/// Returned by `POST …/schematic/validate` (non-persisting check).
#[derive(Debug, Serialize)]
pub struct SchematicValidationReport {
    pub topology_ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topology_error: Option<String>,
    /// Geometry diagnostics the write path (`replace_with_document`) would
    /// also record for this payload — see
    /// `services::schematic_validate::validate_document_geometry`. Kept in
    /// sync with the write path so preflight and save never disagree
    /// (tokito#667 phase 1 slice C fix round).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub document_diagnostics: Vec<super::DocumentDiagnostic>,
    pub erc_warnings: Vec<ErcViolation>,
}
