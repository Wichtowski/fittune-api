use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Bytes,
    http::{Method, StatusCode},
    routing::post,
};
use fittune_api::config::Registration;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::common::TestApp;

/// A provider that answers every request with `answer` and records what it was asked
async fn mock_provider(
    answer: Value,
) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let mock = Router::new().route(
        "/responses",
        post(move |bytes: Bytes| {
            let recorded = recorded.clone();
            let answer = answer.clone();
            async move {
                let input: Value = serde_json::from_slice(&bytes).expect("request JSON");
                recorded.lock().expect("lock").push(input);
                axum::Json(json!({"status":"completed","output":[{"content":[{"type":"output_text","text":answer.to_string()}]}]}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock bind");
    let endpoint = format!(
        "http://{}/responses",
        listener.local_addr().expect("address")
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, mock).await.expect("mock server");
    });
    (endpoint, requests, server)
}

fn app_with_provider(pool: PgPool, endpoint: String) -> TestApp {
    let mut config = crate::common::config(Registration::Open);
    config.openai_key = Some("test-provider-key".into());
    config.openai_endpoint = endpoint;
    TestApp::with_config(pool, config)
}

fn multipart(fields: &[(&str, &str)], image: Option<Vec<u8>>) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend(
            format!(
                "--fixture\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .into_bytes(),
        );
    }
    if let Some(image) = image {
        body.extend(b"--fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"food.png\"\r\nContent-Type: image/png\r\n\r\n");
        body.extend(image);
        body.extend(b"\r\n");
    }
    body.extend(b"--fixture--\r\n");
    body
}

fn png() -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(40, 20)
        .write_to(&mut png, image::ImageFormat::Png)
        .expect("test photo");
    png.into_inner()
}

async fn estimate(app: &TestApp, token: &str, body: Vec<u8>) -> (StatusCode, Value) {
    let (status, _, bytes) = app
        .raw(
            Method::POST,
            "/api/v1/health/products/estimate",
            Some(token),
            Some("multipart/form-data; boundary=fixture"),
            body,
        )
        .await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[sqlx::test(migrator = "fittune_api::db::MIGRATOR")]
async fn suggestions_are_unavailable_without_a_server_key(pool: PgPool) {
    let app = TestApp::new(pool);
    let user = app.register("nokey").await;
    let (_, caps) = app.get("/api/v1/ai/capabilities", &user.token).await;
    assert_eq!(caps, json!({"available": false}));
    let (status, body) = estimate(&app, &user.token, multipart(&[("name", "Skyr")], None)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "ai_unavailable");
    let (status, _) = app
        .post(
            "/api/v1/train/exercises/suggest",
            Some(&user.token),
            json!({"name":"Sled push"}),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        app.request(Method::GET, "/api/v1/ai/capabilities", None, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test(migrator = "fittune_api::db::MIGRATOR")]
async fn product_estimate_sends_name_brand_and_photo_and_returns_checked_values(pool: PgPool) {
    let (endpoint, requests, server) = mock_provider(json!({
        "is_food": true, "name": "Protein bar", "brand": "Acme", "unit": "g",
        "per_100g": {"energy_kcal": 371.6, "protein_g": 33.33, "fat_g": 12.0, "carbs_g": 35.0,
                     "saturated_fat_g": 6.0, "sugars_g": 36.0, "fiber_g": 8.0, "salt_g": 0.456},
        "serving_amount": 60, "serving_name": "1 bar", "confidence": "high",
        "note": "Typical chocolate protein bar"
    }))
    .await;
    let app = app_with_provider(pool.clone(), endpoint);
    let user = app.register("eater").await;
    let (_, caps) = app.get("/api/v1/ai/capabilities", &user.token).await;
    assert_eq!(caps, json!({"available": true}));

    let (status, body) = estimate(&app, &user.token, multipart(&[], None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["fields"]["name"].is_string());
    assert!(requests.lock().expect("lock").is_empty());

    let (status, body) = estimate(
        &app,
        &user.token,
        multipart(&[("name", "Protein bar"), ("brand", "Acme")], Some(png())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["per_100g"]["energy_kcal"], 372.0);
    assert_eq!(body["per_100g"]["protein_g"], 33.3);
    assert_eq!(
        body["per_100g"]["sugars_g"], 35.0,
        "sugars capped at carbohydrate"
    );
    assert_eq!(body["per_100g"]["salt_g"], 0.46);
    assert_eq!(body["unit"], "g");
    assert_eq!(body["serving_amount"], 60.0);
    assert_eq!(body["confidence"], "high");

    let sent = requests.lock().expect("lock")[0].clone();
    assert_eq!(sent["store"], false);
    assert_eq!(sent["text"]["format"]["strict"], true);
    let content = &sent["input"][0]["content"];
    assert!(
        content[0]["image_url"]
            .as_str()
            .is_some_and(|url| url.starts_with("data:image/jpeg;base64,"))
    );
    let text = content[1]["text"].as_str().expect("prompt text");
    assert!(text.contains("Protein bar") && text.contains("Acme"));
    let daily: i32 = sqlx::query_scalar("SELECT attempts FROM ocr_ai_daily WHERE subject = $1")
        .bind(format!("assist:{}", user.id))
        .fetch_one(&pool)
        .await
        .expect("quota row");
    assert_eq!(daily, 1);

    // The product form can save it as an estimate
    let (status, saved) = app
        .post(
            "/api/v1/health/products",
            Some(&user.token),
            json!({"name":"Protein bar","brand":"Acme","per_100g":body["per_100g"],"unit":"g","source":"estimate"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["source"], "estimate");
    server.abort();
}

#[sqlx::test(migrator = "fittune_api::db::MIGRATOR")]
async fn implausible_estimates_and_non_food_are_rejected(pool: PgPool) {
    let (endpoint, _, server) = mock_provider(json!({
        "is_food": true, "name": null, "brand": null, "unit": "g",
        "per_100g": {"energy_kcal": 500, "protein_g": 60, "fat_g": 40, "carbs_g": 40,
                     "saturated_fat_g": null, "sugars_g": null, "fiber_g": null, "salt_g": null},
        "serving_amount": null, "serving_name": null, "confidence": "low", "note": ""
    }))
    .await;
    let app = app_with_provider(pool, endpoint);
    let user = app.register("strange").await;
    let (status, body) = estimate(&app, &user.token, multipart(&[("name", "Mystery")], None)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    server.abort();
}

#[sqlx::test(migrator = "fittune_api::db::MIGRATOR")]
async fn exercise_suggestion_returns_values_the_exercise_form_accepts(pool: PgPool) {
    let (endpoint, requests, server) = mock_provider(json!({
        "is_exercise": true, "tracking": "weight_reps", "primary_muscle": "quadriceps",
        "secondary_muscles": ["glutes", "quadriceps", "calves"], "equipment": "other",
        "requires": [], "difficulty": "intermediate",
        "instructions": "Grip the sled handles\nDrive with short powerful steps"
    }))
    .await;
    let app = app_with_provider(pool, endpoint);
    let user = app.register("pusher").await;

    let (status, _) = app
        .post(
            "/api/v1/train/exercises/suggest",
            Some(&user.token),
            json!({"name":"  "}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, suggestion) = app
        .post(
            "/api/v1/train/exercises/suggest",
            Some(&user.token),
            json!({"name":"Sled push","language":"pl"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{suggestion}");
    assert_eq!(suggestion["primary_muscle"], "quadriceps");
    assert_eq!(suggestion["secondary_muscles"], json!(["glutes", "calves"]));
    let sent = requests.lock().expect("lock")[0].clone();
    let text = sent["input"][0]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(text.contains("Sled push") && text.contains("Polish"));
    let schema = &sent["text"]["format"]["schema"];
    assert!(
        schema["properties"]["requires"]["items"]["enum"]
            .as_array()
            .is_some_and(|items| items.contains(&json!("sledgehammer_tire")))
    );

    // The suggestion goes straight into a new exercise
    let mut input = suggestion.clone();
    input["name"] = json!("Sled push");
    let (status, created) = app
        .post("/api/v1/train/exercises", Some(&user.token), input)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    // Six suggestions a minute per user
    for _ in 0..5 {
        app.post(
            "/api/v1/train/exercises/suggest",
            Some(&user.token),
            json!({"name":"Sled push"}),
        )
        .await;
    }
    let (status, body) = app
        .post(
            "/api/v1/train/exercises/suggest",
            Some(&user.token),
            json!({"name":"Sled push"}),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(requests.lock().expect("lock").len(), 6);
    server.abort();
}
