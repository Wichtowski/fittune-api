pub mod model;
pub mod parser;
mod provider;
mod routes;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::{
    error::{ApiError, ApiResult},
    rate_limit::RateLimiter,
};

pub use routes::router;

pub struct Runtime {
    pub client: reqwest::Client,
    pub ai: Arc<Semaphore>,
    pub rapid: Arc<Semaphore>,
    users: Mutex<HashSet<Uuid>>,
    pub ai_rate: RateLimiter,
    pub rapid_rate: RateLimiter,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(25))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("valid OCR HTTP client"),
            ai: Arc::new(Semaphore::new(2)),
            rapid: Arc::new(Semaphore::new(1)),
            users: Mutex::new(HashSet::new()),
            ai_rate: RateLimiter::new(2, Duration::from_secs(60)),
            rapid_rate: RateLimiter::new(10, Duration::from_secs(60)),
        }
    }
}

pub struct Admission {
    runtime: Arc<Runtime>,
    user: Uuid,
    _permit: OwnedSemaphorePermit,
}
impl Drop for Admission {
    fn drop(&mut self) {
        self.runtime
            .users
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.user);
    }
}
impl Runtime {
    pub fn admit(self: &Arc<Self>, user: Uuid, ai: bool) -> ApiResult<Admission> {
        let permit = (if ai { &self.ai } else { &self.rapid })
            .clone()
            .try_acquire_owned()
            .map_err(|_| ApiError::OcrUnavailable("OCR is busy; try again shortly".into()))?;
        if !self
            .users
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(user)
        {
            return Err(ApiError::OcrUnavailable(
                "Another extraction is already running".into(),
            ));
        }
        Ok(Admission {
            runtime: self.clone(),
            user,
            _permit: permit,
        })
    }
}

pub async fn reserve_daily(db: &sqlx::PgPool, user: Uuid) -> ApiResult<()> {
    let budgets = [(user.to_string(), 20), ("global".to_owned(), 200)];
    match crate::assist::reserve_daily(db, &budgets).await? {
        Some(seconds) => Err(ApiError::OcrRateLimited(seconds)),
        None => Ok(()),
    }
}
