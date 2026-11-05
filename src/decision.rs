//! Client for the local SystemOne fauna-presence decision model.
//!
//! Errors are never negative detections. The scanner applies its normal retry policy.

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

use crate::configuration::DecisionConfig;
use crate::domain::Timestamp;
use crate::error::{AppError, AppResult, ErrorCategory};
use crate::http::{HttpClientConfig, Origin, SharedHttpClient};

/// Prompt kept separate from the request construction for later refinement.
pub const FAUNA_PROMPT: &str = "Does this image contain at least one actual visible animal (wild or domestic)? Count only real animals, not pictures, statues, toys, shadows, or other animal-like objects. Do not identify species or locate animals.";

/// Latest successful decision, independent of any later vision classification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DecisionRecord {
    pub probability: f64,
    pub threshold: f64,
    pub model: String,
    pub prompt: String,
    pub rejected: bool,
    pub processing_generation: i64,
    pub request_started_at: Timestamp,
    pub request_completed_at: Timestamp,
}

impl DecisionRecord {
    pub fn validate(&self) -> AppResult<()> {
        if !self.probability.is_finite()
            || !(0.0..=1.0).contains(&self.probability)
            || !self.threshold.is_finite()
            || !(0.0..=1.0).contains(&self.threshold)
            || self.rejected != (self.probability <= self.threshold)
            || self.model.trim().is_empty()
            || self.prompt.trim().is_empty()
            || self.request_completed_at < self.request_started_at
        {
            return Err(AppError::new(
                ErrorCategory::Database,
                "record_decision",
                "invalid decision record",
            ));
        }
        Ok(())
    }
}

/// A local SystemOne client. The endpoint is the complete request URL.
#[derive(Debug)]
pub struct DecisionClient {
    http: SharedHttpClient,
    endpoint: Url,
    model: String,
    prompt: String,
    threshold: f64,
}

#[derive(Deserialize)]
struct Response {
    answers: Answers,
}

#[derive(Deserialize)]
struct Answers {
    wildlife: Answer,
}

#[derive(Deserialize)]
struct Answer {
    noul: f64,
}

fn parse_probability(body: &[u8]) -> AppResult<f64> {
    let response: Response = serde_json::from_slice(body).map_err(|_| {
        AppError::new(
            ErrorCategory::ClassifierResponse,
            "decision_response",
            "invalid decision response",
        )
    })?;
    let probability = response.answers.wildlife.noul;
    if !probability.is_finite() || !(0.0..=1.0).contains(&probability) {
        return Err(AppError::new(
            ErrorCategory::ClassifierResponse,
            "decision_response",
            "decision probability is outside [0, 1]",
        ));
    }
    Ok(probability)
}

impl DecisionClient {
    /// Build only when explicitly enabled. Omission and disabled settings make no requests.
    pub fn from_optional_config(config: Option<&DecisionConfig>) -> AppResult<Option<Self>> {
        config
            .filter(|config| config.enabled)
            .map(Self::from_config)
            .transpose()
    }

    pub fn from_config(config: &DecisionConfig) -> AppResult<Self> {
        config.validate()?;
        let mut client = Self::new(
            config.endpoint.clone(),
            config.model.clone(),
            Duration::from_secs(config.request_timeout_seconds),
        )?;
        client.prompt = config.prompt.clone();
        client.threshold = config.threshold;
        Ok(client)
    }

    pub fn record(
        &self,
        probability: f64,
        generation: i64,
        started: Timestamp,
        completed: Timestamp,
    ) -> DecisionRecord {
        DecisionRecord {
            probability,
            threshold: self.threshold,
            model: self.model.clone(),
            prompt: self.prompt.clone(),
            rejected: probability <= self.threshold,
            processing_generation: generation,
            request_started_at: started,
            request_completed_at: completed,
        }
    }

    /// Construct a client with redirects disabled and a bounded request timeout.
    pub fn new(endpoint: Url, model: String, timeout: Duration) -> AppResult<Self> {
        Origin::from_url(&endpoint)?;
        if model.trim().is_empty() {
            return Err(AppError::new(
                ErrorCategory::Configuration,
                "decision_client",
                "decision model must not be empty",
            ));
        }
        let http = SharedHttpClient::build(HttpClientConfig {
            connect_timeout: timeout,
            request_timeout: timeout,
            allow_invalid_tls_certificates: false,
        })?;
        Ok(Self {
            http,
            endpoint,
            model,
            prompt: FAUNA_PROMPT.to_owned(),
            threshold: 0.6,
        })
    }

    /// Return a probability; transport, HTTP and malformed-response errors are not negative decisions.
    pub async fn decide(&self, jpeg: &[u8]) -> AppResult<f64> {
        let request = json!({
            "model": self.model,
            "state": "A photograph captured by an outdoor security camera.",
            "images": [format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg))],
            "questions": {"wildlife": {"type": "noul", "instructions": self.prompt}}
        });
        let mut response = self
            .http
            .inner()
            .post(self.endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(request.to_string())
            .send()
            .await
            .map_err(|_| {
                AppError::new(
                    ErrorCategory::ClassifierTransport,
                    "decision_request",
                    "decision request failed",
                )
            })?;
        if !response.status().is_success() {
            return Err(AppError::new(
                ErrorCategory::ClassifierTransport,
                "decision_request",
                "decision endpoint returned an unsuccessful status",
            )
            .with_http_status(response.status().as_u16()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            AppError::new(
                ErrorCategory::ClassifierTransport,
                "decision_response",
                "failed to read decision response",
            )
        })? {
            if body.len().saturating_add(chunk.len()) > 65536 {
                return Err(AppError::new(
                    ErrorCategory::ClassifierTransport,
                    "decision_response",
                    "decision response too large",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        parse_probability(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_probability_and_rejects_invalid_responses() {
        assert_eq!(
            parse_probability(br#"{"answers":{"wildlife":{"noul":0.6}}}"#).unwrap(),
            0.6
        );
        for input in [
            r#"{}"#,
            r#"{"answers":{"wildlife":{"noul":-0.1}}}"#,
            r#"{"answers":{"wildlife":{"noul":1.1}}}"#,
            r#"{"answers":{"wildlife":{"noul":"0.6"}}}"#,
        ] {
            assert!(parse_probability(input.as_bytes()).is_err());
        }
    }
}
