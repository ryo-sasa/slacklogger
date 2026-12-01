//! Fixed official Slack transport; the source owns pagination and method pacing.

use crate::directory::{
    DIRECTORY_MAX_RESPONSE_BYTES, DIRECTORY_PAGE_SIZE, DirectoryFetchLimits, DirectoryHttpResponse,
    DirectoryHttpTransport, DirectoryRequest, SlackDirectorySource,
};
use crate::slack_api::{BudgetBinding, BudgetGateError, duration_seconds_ceil};
use crate::slack_http;
use archive_core::directory::DirectoryError;
use archive_core::slack_budget::{SlackMethod, SlackMethodPolicy, SlackRequestBudget};
use async_trait::async_trait;
use reqwest::{Client, Method, header::RETRY_AFTER};
use std::{sync::Arc, time::Duration};

struct Transport {
    client: Client,
    token: String,
    budget: Option<BudgetBinding>,
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Result<Option<u32>, DirectoryError> {
    let values = headers.get_all(RETRY_AFTER);
    let mut values = values.iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(DirectoryError::Incomplete);
    }
    first
        .map(|value| {
            let text = value.to_str().map_err(|_| DirectoryError::Incomplete)?;
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(DirectoryError::Incomplete);
            }
            if text.len() > 10 {
                return Err(DirectoryError::Blocked);
            }
            text.parse().map_err(|_| DirectoryError::Blocked)
        })
        .transpose()
}

#[async_trait]
impl DirectoryHttpTransport for Transport {
    async fn execute(
        &self,
        request: DirectoryRequest,
    ) -> Result<DirectoryHttpResponse, DirectoryError> {
        let method = match request {
            DirectoryRequest::AuthTest => Method::POST,
            _ => Method::GET,
        };
        let mut query = Vec::new();
        if let DirectoryRequest::UsersList { ref cursor } = request {
            query.push(("limit", DIRECTORY_PAGE_SIZE.to_string()));
            if let Some(cursor) = cursor {
                if cursor.len() > 1024
                    || cursor.is_empty()
                    || !cursor.bytes().all(|b| b.is_ascii_graphic())
                {
                    return Err(DirectoryError::Configuration);
                }
                query.push(("cursor", cursor.clone()));
            }
        }
        let slack_method =
            SlackMethod::from_endpoint(request.endpoint()).ok_or(DirectoryError::Configuration)?;
        if let Some(budget) = &self.budget {
            budget
                .reserve(slack_method)
                .await
                .map_err(budget_directory_error)?;
        }
        let outgoing = self
            .client
            .request(
                method,
                format!("https://slack.com/api/{}", request.endpoint()),
            )
            .bearer_auth(&self.token)
            .query(&query);
        let mut response = slack_http::send(outgoing)
            .await
            .map_err(|_| DirectoryError::Unavailable)?;
        // Process 429 before other header validation; even an ambiguous deadline
        // must become a sticky shared block before an error is returned.
        if response.status().as_u16() == 429
            && let Some(budget) = &self.budget
        {
            let wait = budget
                .record_rate_limit(slack_method, response.headers())
                .await
                .map_err(budget_directory_error)?;
            return Ok(DirectoryHttpResponse {
                status: 429,
                retry_after_seconds: Some(
                    u32::try_from(duration_seconds_ceil(wait))
                        .map_err(|_| DirectoryError::Blocked)?,
                ),
                body: Vec::new(),
            });
        }
        response
            .headers()
            .iter()
            .try_fold(0usize, |size, (key, value)| {
                size.checked_add(key.as_str().len())
                    .and_then(|n| n.checked_add(value.as_bytes().len()))
                    .filter(|n| *n <= 16384)
                    .ok_or(DirectoryError::Capacity)
            })?;
        let status = response.status().as_u16();
        let retry_after_seconds = if self.budget.is_some() {
            None
        } else {
            retry_after(response.headers())?
        };
        // Never retain upstream error bodies. The source maps fixed status codes.
        if !(200..=299).contains(&status) {
            return Ok(DirectoryHttpResponse {
                status,
                retry_after_seconds,
                body: Vec::new(),
            });
        }
        if response
            .content_length()
            .is_some_and(|size| size > DIRECTORY_MAX_RESPONSE_BYTES as u64)
        {
            return Err(DirectoryError::Capacity);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| DirectoryError::Unavailable)?
        {
            if body
                .len()
                .checked_add(chunk.len())
                .is_none_or(|size| size > DIRECTORY_MAX_RESPONSE_BYTES)
            {
                return Err(DirectoryError::Capacity);
            }
            body.extend_from_slice(&chunk);
        }
        if let Some(budget) = &self.budget
            && let Some(wait) = budget
                .observe_json_rate_limit(slack_method, &body, response.headers())
                .await
                .map_err(budget_directory_error)?
        {
            return Err(budget_directory_error(BudgetGateError::Deferred(wait)));
        }
        if let Some(budget) = &self.budget
            && matches!(request, DirectoryRequest::AuthTest)
        {
            let value: serde_json::Value =
                serde_json::from_slice(&body).map_err(|_| DirectoryError::Incomplete)?;
            if value.get("ok").and_then(serde_json::Value::as_bool) == Some(true)
                && value.get("team_id").and_then(serde_json::Value::as_str)
                    != Some(budget.team_id())
            {
                return Err(DirectoryError::Rejected);
            }
        }
        Ok(DirectoryHttpResponse {
            status,
            retry_after_seconds,
            body,
        })
    }
}

pub fn build_source(token: String) -> Result<SlackDirectorySource, DirectoryError> {
    build(token, None)
}

/// Runtime must verify that the injected binding matches its exact workspace/team.
pub fn build_source_with_budget(
    token: String,
    budget: Arc<dyn SlackRequestBudget>,
    policy: SlackMethodPolicy,
) -> Result<SlackDirectorySource, DirectoryError> {
    build(token, Some(BudgetBinding::new(budget, policy)))
}

/// Preferred new runtime builder: reject a mismatched internal/team binding
/// before any HTTP. No change to the independently owned directory source API.
pub fn build_source_for_workspace_with_budget(
    token: String,
    scope: &archive_core::directory::WorkspaceDirectoryScope,
    budget: Arc<dyn SlackRequestBudget>,
    policy: SlackMethodPolicy,
) -> Result<SlackDirectorySource, DirectoryError> {
    scope.validate()?;
    if budget.scope().workspace_id() != scope.workspace_id
        || budget.scope().team_id() != scope.team_id
    {
        return Err(DirectoryError::Configuration);
    }
    build_source_with_budget(token, budget, policy)
}

fn budget_directory_error(error: BudgetGateError) -> DirectoryError {
    match error {
        BudgetGateError::Deferred(wait) => match u32::try_from(duration_seconds_ceil(wait)) {
            Ok(retry_after_seconds) => DirectoryError::RateLimited {
                retry_after_seconds,
            },
            Err(_) => DirectoryError::Blocked,
        },
        BudgetGateError::Blocked => DirectoryError::Blocked,
        BudgetGateError::Unavailable => DirectoryError::Unavailable,
    }
}

fn build(
    token: String,
    budget: Option<BudgetBinding>,
) -> Result<SlackDirectorySource, DirectoryError> {
    if token.is_empty() || token.len() > 4096 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(DirectoryError::Configuration);
    }
    let client = slack_http::client_builder(slack_http::CONNECT_TIMEOUT)
        .build()
        .map_err(|_| DirectoryError::Configuration)?;
    SlackDirectorySource::new(
        Arc::new(Transport {
            client,
            token,
            budget,
        }),
        DirectoryFetchLimits {
            timeout: Duration::from_secs(120),
            ..DirectoryFetchLimits::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn directory_retry_deadline_is_never_truncated_or_ambiguous() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), Ok(None));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("4294967295"));
        assert_eq!(retry_after(&headers), Ok(Some(u32::MAX)));
        headers.append(RETRY_AFTER, HeaderValue::from_static("1"));
        assert_eq!(retry_after(&headers), Err(DirectoryError::Incomplete));
        headers.clear();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("4294967296"));
        assert_eq!(retry_after(&headers), Err(DirectoryError::Blocked));
        for value in ["-1", "1.5", "", "forever"] {
            headers.clear();
            headers.insert(RETRY_AFTER, HeaderValue::from_str(value).unwrap());
            assert_eq!(retry_after(&headers), Err(DirectoryError::Incomplete));
        }
    }
}
