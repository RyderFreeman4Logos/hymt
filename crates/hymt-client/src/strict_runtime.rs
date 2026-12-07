//! Live named observation state shared across detached translation invocations.

use std::borrow::Cow;

use reqwest::{header::HeaderMap, RequestBuilder};
use tokio::time::Instant;

use super::*;

pub(super) struct NamedRuntime(tokio::sync::Mutex<Option<Observation>>);

struct Observation {
    runtime: BackendRuntimeInfo,
    started_at: Option<Instant>,
}

impl Observation {
    fn is_current(&self) -> bool {
        self.started_at
            .is_none_or(|start| start.elapsed() < BACKEND_PREFLIGHT_TTL)
            && unix_timestamp_secs()
                .checked_sub(self.runtime.observed_at_unix_secs)
                .is_some_and(|age| age < BACKEND_PREFLIGHT_TTL.as_secs())
    }
}

impl NamedRuntime {
    pub(super) fn for_config(config: &HotConfig) -> Option<Arc<Self>> {
        (config.named_profile().is_some() && config.strict_backend_preflight()).then(|| {
            Arc::new(Self(tokio::sync::Mutex::new(
                config.backend_runtime_info().map(|runtime| Observation {
                    runtime,
                    started_at: None,
                }),
            )))
        })
    }

    #[cfg(test)]
    pub(super) async fn age_observation(&self, age: Duration) {
        let mut latest = self.0.lock().await;
        let latest = latest.as_mut().unwrap();
        latest.runtime.observed_at_unix_secs = unix_timestamp_secs() - age.as_secs();
    }
}

impl TranslationClient {
    pub(super) async fn named_backend_preflight(
        &self,
        named: &NamedRuntime,
        force_refresh: bool,
        enforce_strict: bool,
        publish: bool,
    ) -> Result<BackendPreflight, ClientError> {
        let mut latest = named.0.lock().await;
        let configured = self.configured_backend_info()?;
        let fresh_probe = force_refresh || !latest.as_ref().is_some_and(Observation::is_current);
        if fresh_probe {
            // Drop the old lease before I/O, including when a refresh is cancelled.
            *latest = None;
            let config = &self.inner.config;
            let headers = if config.is_general_translation() {
                self.general_headers()?
            } else {
                self.build_headers()
            };
            let max_retries = if enforce_strict {
                config.network_max_retries()
            } else {
                0
            };
            let started_at = Instant::now();
            let runtime = self
                .fetch_backend_runtime(
                    configured.backend,
                    unix_timestamp_secs(),
                    max_retries,
                    headers,
                )
                .await;
            *latest = Some(Observation {
                runtime,
                started_at: Some(started_at),
            });
        }
        let observation = latest.as_ref().ok_or_else(|| {
            ClientError::BackendPreflight("runtime observation is unavailable".to_owned())
        })?;
        let warnings = self.preflight_warnings(&observation.runtime, &configured)?;
        if fresh_probe {
            self.log_incomplete_sampler_defaults(&observation.runtime, &configured);
        }
        if publish && !self.pinned_named_runtime {
            self.inner
                .config
                .set_backend_runtime_info(observation.runtime.clone());
        }
        let report =
            self.backend_preflight_report(observation.runtime.clone(), warnings, enforce_strict)?;
        if !publish
            && !self
                .inner
                .config
                .backend_runtime_info()
                .is_some_and(|pinned| pinned.matches_inference_scope(&report.runtime))
        {
            return Err(ClientError::NamedRuntimeChanged);
        }
        if enforce_strict && !observation.is_current() {
            return Err(ClientError::BackendPreflight(
                "runtime observation expired before dispatch".to_owned(),
            ));
        }
        Ok(report)
    }

    /// Freeze the admitted runtime for planning, request construction and cache identity.
    /// Live dispatch can refresh its evidence without replacing these request settings.
    pub fn pin_named_runtime(self) -> Result<Self, ClientError> {
        if self.inner.named_runtime.is_none() || self.pinned_named_runtime {
            return Ok(self);
        }
        let mut pinned = self.with_config(self.inner.config.detached_snapshot())?;
        pinned.pinned_named_runtime = true;
        Ok(pinned)
    }

    pub(super) async fn prepare_completion_client(&self) -> Result<Cow<'_, Self>, ClientError> {
        if self.inner.named_runtime.is_none() || self.pinned_named_runtime {
            return Ok(Cow::Borrowed(self));
        }
        // Raw client callers have no admitted translation plan. Capture their scope
        // before building the payload; subsequent network retries keep that scope.
        let preflight = self.preflight_backend().await?;
        let config = self.inner.config.detached_snapshot();
        config.set_backend_runtime_info(preflight.runtime);
        let mut pinned = self.with_config(config)?;
        pinned.pinned_named_runtime = true;
        Ok(Cow::Owned(pinned))
    }

    pub(super) async fn completion_attempt(
        &self,
        url: &str,
        payload: &ChatPayload,
        headers: &HeaderMap,
    ) -> Result<RequestBuilder, ClientError> {
        let request = self
            .inner
            .http
            .post(url)
            .headers(headers.clone())
            .json(payload);
        if let Some(named) = &self.inner.named_runtime {
            self.named_backend_preflight(named, false, true, false)
                .await?;
        }
        Ok(request)
    }
}
