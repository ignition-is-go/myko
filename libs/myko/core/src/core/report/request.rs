//! `ReportRequest` wrapper type.

use std::{fmt::Debug, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::traits::{AnyReport, ReportId, ReportIdStatic, ReportOutputType, ReportParams};
use crate::{TS, common::with_transaction::WithTransaction};

/// Wraps report parameters with transaction metadata.
///
/// This type adds `tx` (transaction ID) to any report parameters struct.
/// Uses `#[serde(flatten)]` to serialize as a flat structure.
///
/// # Example
///
/// ```rust,no_run
/// use serde::{Deserialize, Serialize};
/// use myko::report::ReportRequest;
///
/// // Report params (what user defines):
/// #[derive(Clone, Debug, Serialize, Deserialize)]
/// pub struct LocalNodeStatsOutput {
///     pub client_count: usize,
/// }
///
/// #[derive(Clone, Debug, Serialize, Deserialize)]
/// pub struct LocalNodeStats {}
///
/// // Create a request:
/// let request = ReportRequest::new(LocalNodeStats {});
///
/// // Reuse tx for correlation when needed:
/// let _same_tx = ReportRequest::with_tx(LocalNodeStats {}, request.tx.clone());
///
/// // Serializes to: { "tx": "...", ...params }
/// ```
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ReportRequest<R> {
    pub tx: Arc<str>,
    #[serde(flatten)]
    pub report: R,
}

impl<R> ReportRequest<R> {
    /// Create a new report request with auto-generated tx.
    pub fn new(report: R) -> Self {
        Self {
            tx: Uuid::new_v4().to_string().into(),
            report,
        }
    }

    /// Create a new report request with a specific tx.
    /// Used when composing reports from within another reactive context.
    pub const fn with_tx(report: R, tx: Arc<str>) -> Self {
        Self { tx, report }
    }
}

impl<R: Default> Default for ReportRequest<R> {
    fn default() -> Self {
        Self::new(R::default())
    }
}

/// Convert report params directly into a `ReportRequest`.
/// This only works for types that implement `ReportParams` (actual report param structs),
/// not for `ReportRequest` itself, which avoids ambiguity with From<&`ReportRequest`<R>>.
impl<R: ReportParams> From<R> for ReportRequest<R> {
    fn from(report: R) -> Self {
        Self::new(report)
    }
}

/// Convert a reference to a `ReportRequest` into an owned `ReportRequest` by cloning.
impl<R: Clone> From<&Self> for ReportRequest<R> {
    fn from(request: &Self) -> Self {
        request.clone()
    }
}

impl<R: Send + Sync + 'static> WithTransaction for ReportRequest<R> {
    fn tx_id(&self) -> Arc<str> {
        self.tx.clone()
    }
}

impl<R: ReportId> ReportId for ReportRequest<R> {
    fn report_id(&self) -> Arc<str> {
        self.report.report_id()
    }
}

impl<R: ReportIdStatic> ReportIdStatic for ReportRequest<R> {
    const SERVICE_ID: Option<crate::ServiceTypeId> = R::SERVICE_ID;

    fn report_id_static() -> &'static str {
        R::report_id_static()
    }
}

impl<R: ReportOutputType> ReportOutputType for ReportRequest<R> {
    type Output = R::Output;
}

impl<R: ReportId + ReportIdStatic + Serialize + Debug + Send + Sync + 'static> AnyReport
    for ReportRequest<R>
{
    fn service_id(&self) -> Option<crate::ServiceTypeId> {
        R::SERVICE_ID
    }

    fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}
