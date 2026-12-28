//! AI suggestions: short structured drafts from the server's OpenAI key, such as a product's
//! nutrition from its name or the details of an exercise. Users review every suggestion in a
//! form before anything is saved, so nothing here writes to the database except the quota

use std::{io::Cursor, sync::Arc, time::Duration};

use axum::{Router, extract::State, routing::get};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, imageops::FilterType};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::{
    app::AppState,
    auth::Auth,
    error::{ApiError, ApiResult},
    rate_limit::RateLimiter,
};

/// Suggestions a user may ask for per minute, and per UTC day
const PER_MINUTE: u32 = 6;
const PER_USER_DAY: i32 = 100;
/// Every user's suggestions together per UTC day, a ceiling on provider spend
const GLOBAL_DAY: i32 = 1000;
/// Provider requests in flight at once; more are turned away rather than queued
const CONCURRENT: usize = 4;
/// Longest side of a photo sent to the model, enough to read a pack front
const IMAGE_SIDE: u32 = 1024;
pub const MAX_IMAGE_UPLOAD: usize = 6 * 1024 * 1024;

pub struct Runtime {
    client: reqwest::Client,
    permits: Arc<Semaphore>,
    rate: RateLimiter,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(25))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("valid AI HTTP client"),
            permits: Arc::new(Semaphore::new(CONCURRENT)),
            rate: RateLimiter::new(PER_MINUTE, Duration::from_secs(60)),
        }
    }
}

pub fn router() -> Router<AppState> {
    Router::new().route("/ai/capabilities", get(capabilities))
}

async fn capabilities(State(state): State<AppState>, _auth: Auth) -> axum::Json<Value> {
    axum::Json(json!({ "available": state.config.openai_key.is_some() }))
}

/// Lets one suggestion for `user` through: a free slot, the per-minute limit and the daily
/// quota. Hold the permit until the provider answers
pub async fn admit(state: &AppState, user: Uuid) -> ApiResult<OwnedSemaphorePermit> {
    if state.config.openai_key.is_none() {
        return Err(ApiError::AiUnavailable(
            "AI suggestions are not configured".into(),
        ));
    }
    let permit = state
        .assist
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::AiUnavailable("AI is busy; try again shortly".into()))?;
    if !state.assist.rate.try_record(&user.to_string()) {
        return Err(ApiError::AiRateLimited(60));
    }
    let budgets = [
        (format!("assist:{user}"), PER_USER_DAY),
        ("assist:global".to_owned(), GLOBAL_DAY),
    ];
    if let Some(seconds) = reserve_daily(&state.db, &budgets).await? {
        return Err(ApiError::AiRateLimited(seconds));
    }
    Ok(permit)
}

/// Counts one attempt against every `(subject, max)` budget for the current UTC day, all or
/// nothing. Returns the seconds until midnight UTC when a budget is spent. Failed provider calls
/// count too, since they may still be charged
pub async fn reserve_daily(db: &sqlx::PgPool, budgets: &[(String, i32)]) -> ApiResult<Option<u64>> {
    let mut tx = db.begin().await?;
    // ponytail: one quota lock for this single API instance, partition by day if throughput grows
    sqlx::query("SELECT pg_advisory_xact_lock(473330)")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM ocr_ai_daily WHERE day < (now() AT TIME ZONE 'UTC')::date")
        .execute(&mut *tx)
        .await?;
    for (subject, max) in budgets {
        let count: Option<i32> = sqlx::query_scalar("INSERT INTO ocr_ai_daily (day,subject,attempts) VALUES ((now() AT TIME ZONE 'UTC')::date,$1,1) ON CONFLICT (day,subject) DO UPDATE SET attempts = ocr_ai_daily.attempts + 1 WHERE ocr_ai_daily.attempts < $2 RETURNING attempts")
            .bind(subject).bind(max).fetch_optional(&mut *tx).await?;
        if count.is_none() {
            let seconds: i64 = sqlx::query_scalar("SELECT ceil(extract(epoch FROM (((now() AT TIME ZONE 'UTC')::date + 1)::timestamp - (now() AT TIME ZONE 'UTC'))))::bigint").fetch_one(&mut *tx).await?;
            return Ok(Some(seconds.max(1) as u64));
        }
    }
    tx.commit().await?;
    Ok(None)
}

/// One request to the model whose answer must match `schema`
pub struct Prompt<'a> {
    /// Names the answer's schema for the provider
    pub name: &'a str,
    pub instructions: &'a str,
    pub text: String,
    /// JPEG from [`prepare_image`]
    pub image: Option<Vec<u8>>,
    pub schema: Value,
    pub max_output_tokens: u32,
}

/// Asks the admin-selected model and parses its strictly structured answer as `T`
pub async fn structured<T: DeserializeOwned>(state: &AppState, prompt: Prompt<'_>) -> ApiResult<T> {
    let key = state
        .config
        .openai_key
        .as_ref()
        .ok_or_else(|| ApiError::AiUnavailable("AI suggestions are not configured".into()))?;
    let model = crate::admin::model_setting(&state.db).await?.ocr_model;
    let mut content = Vec::new();
    if let Some(image) = prompt.image {
        content.push(json!({"type":"input_image","image_url":format!("data:image/jpeg;base64,{}", STANDARD.encode(image))}));
    }
    content.push(json!({"type":"input_text","text":prompt.text}));
    let body = json!({
        "model": model,
        "store": false,
        "max_output_tokens": prompt.max_output_tokens,
        "reasoning": {"effort": if model == "gpt-6-luna" {"none"} else {"low"}},
        "instructions": prompt.instructions,
        "input": [{"role":"user","content":content}],
        "text": {"format":{"type":"json_schema","name":prompt.name,"strict":true,"schema":prompt.schema}},
    });
    let response = state
        .assist
        .client
        .post(&state.config.openai_endpoint)
        .bearer_auth(key)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|_| ApiError::AiUnavailable("AI timed out or is unavailable".into()))?;
    decode(&read_json(response).await?)
}

async fn read_json(mut response: reqwest::Response) -> ApiResult<Value> {
    if !response.status().is_success() {
        tracing::warn!(status = %response.status(), "AI provider request failed");
        return Err(ApiError::AiUnavailable(
            "AI could not answer; try again".into(),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ApiError::AiUnavailable("AI answer could not be read".into()))?
    {
        if bytes.len() + chunk.len() > 128 * 1024 {
            return Err(ApiError::AiUnavailable("AI answer was too large".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| ApiError::AiUnavailable("Invalid AI answer".into()))
}

/// The structured answer of a Responses API reply
pub fn decode<T: DeserializeOwned>(response: &Value) -> ApiResult<T> {
    if response["status"] != "completed" {
        return Err(ApiError::AiUnavailable(
            "AI did not finish its answer; try again".into(),
        ));
    }
    let content: Vec<_> = response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["content"].as_array())
        .flatten()
        .collect();
    if content.iter().any(|v| v["type"] == "refusal") {
        return Err(ApiError::AiUnavailable(
            "AI declined this request; fill the form in yourself".into(),
        ));
    }
    let text = content
        .iter()
        .find(|v| v["type"] == "output_text")
        .and_then(|v| v["text"].as_str())
        .ok_or_else(|| ApiError::AiUnavailable("AI returned no answer".into()))?;
    serde_json::from_str(text).map_err(|_| ApiError::AiUnavailable("Invalid AI answer".into()))
}

/// Decodes a JPEG, PNG or WebP photo, applies its orientation and re-encodes it as a small
/// JPEG without metadata. CPU heavy, so call it from a blocking task
pub fn prepare_image(bytes: &[u8]) -> ApiResult<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| ApiError::validation("file", "Invalid image"))?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)
    ) {
        return Err(ApiError::validation(
            "file",
            "Use a JPEG, PNG or WebP image",
        ));
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(6000);
    limits.max_image_height = Some(6000);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| ApiError::validation("file", "Invalid or oversized image"))?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > 12_000_000 {
        return Err(ApiError::validation(
            "file",
            "Image dimensions are too large",
        ));
    }
    let orientation = decoder
        .orientation()
        .map_err(|_| ApiError::validation("file", "Invalid image metadata"))?;
    let mut decoded = DynamicImage::from_decoder(decoder)
        .map_err(|_| ApiError::validation("file", "Invalid image"))?;
    decoded.apply_orientation(orientation);
    let resized = if decoded.width().max(decoded.height()) > IMAGE_SIDE {
        decoded.resize(IMAGE_SIDE, IMAGE_SIDE, FilterType::Triangle)
    } else {
        decoded
    };
    let mut out = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&resized.to_rgb8())
        .map_err(|_| ApiError::validation("file", "Could not prepare the image"))?;
    Ok(out.into_inner())
}

/// JSON schema helpers for strict structured output, where every property is required and
/// optional values are nullable instead
pub mod schema {
    use serde::Serialize;
    use serde_json::{Map, Value, json};

    pub fn object(properties: &[(&str, Value)]) -> Value {
        let required: Vec<&str> = properties.iter().map(|(name, _)| *name).collect();
        let properties: Map<String, Value> = properties
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        json!({"type":"object","additionalProperties":false,"required":required,"properties":properties})
    }

    pub fn number() -> Value {
        json!({"type":"number"})
    }

    pub fn nullable_number() -> Value {
        json!({"type":["number","null"]})
    }

    pub fn string() -> Value {
        json!({"type":"string"})
    }

    pub fn nullable_string() -> Value {
        json!({"type":["string","null"]})
    }

    pub fn boolean() -> Value {
        json!({"type":"boolean"})
    }

    /// A string limited to the serialized names of `values`
    pub fn one_of<T: Serialize>(values: &[T]) -> Value {
        json!({"type":"string","enum":names(values)})
    }

    pub fn many_of<T: Serialize>(values: &[T]) -> Value {
        json!({"type":"array","items":{"type":"string","enum":names(values)}})
    }

    fn names<T: Serialize>(values: &[T]) -> Vec<Value> {
        values
            .iter()
            .map(|value| serde_json::to_value(value).expect("enum serializes to a string"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize, Debug, PartialEq)]
    struct Answer {
        value: i32,
    }

    fn reply(text: &str) -> Value {
        json!({"status":"completed","output":[{"content":[{"type":"output_text","text":text}]}]})
    }

    #[test]
    fn decodes_only_completed_parsable_answers() {
        assert_eq!(
            decode::<Answer>(&reply(r#"{"value":3}"#)).expect("valid answer"),
            Answer { value: 3 }
        );
        assert!(decode::<Answer>(&reply("not json")).is_err());
        assert!(decode::<Answer>(&json!({"status":"incomplete","output":[]})).is_err());
        assert!(
            decode::<Answer>(
                &json!({"status":"completed","output":[{"content":[{"type":"refusal"}]}]})
            )
            .is_err()
        );
    }

    #[test]
    fn prepared_images_are_small_jpegs() {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(3000, 1500)
            .write_to(&mut png, ImageFormat::Png)
            .expect("encode source");
        let prepared = prepare_image(png.get_ref()).expect("valid image");
        assert_eq!(
            image::guess_format(&prepared).expect("format"),
            ImageFormat::Jpeg
        );
        let decoded = image::load_from_memory(&prepared).expect("decodes");
        assert_eq!((decoded.width(), decoded.height()), (1024, 512));
        assert!(prepare_image(b"not an image").is_err());
    }

    #[test]
    fn strict_schemas_require_every_property() {
        let value = schema::object(&[("a", schema::number()), ("b", schema::nullable_string())]);
        assert_eq!(value["required"], json!(["a", "b"]));
        assert_eq!(value["additionalProperties"], false);
    }
}
