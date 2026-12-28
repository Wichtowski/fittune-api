//! What a user can read about their friends. Visibility is always decided by [`access`]

use std::collections::HashMap;

use axum::extract::State;
use chrono::Utc;
use serde::Deserialize;
use uuid::Uuid;

use super::{
    access,
    model::{FeedEntry, FeedItem, Friend, Resource, Sharing},
    repo,
};
use crate::{
    activities,
    app::AppState,
    auth::Auth,
    error::{ApiError, ApiResult},
    extract::{Path, Query},
    pagination::{self, Page},
    photos::{self, FileQuery},
    stats::{
        self,
        model::{ExerciseRecord, Overview, PeriodQuery},
    },
    workouts::{self, repo::StatusFilter},
};

#[derive(Debug, Deserialize)]
pub struct FeedQuery {
    cursor: Option<String>,
    limit: Option<i64>,
    /// Mixes the viewer's own workouts, activities and photos in, for a home feed
    #[serde(default)]
    include_self: bool,
}

/// Recent finished workouts, activities and progress photos of every friend who shares them
pub async fn feed(
    State(state): State<AppState>,
    auth: Auth,
    Query(query): Query<FeedQuery>,
) -> ApiResult<axum::Json<Page<FeedEntry>>> {
    let mut friends = access::friends(&state.db, auth.user_id(), None).await?;
    if query.include_self {
        let user = repo::find_user(&state.db, auth.user_id())
            .await?
            .ok_or(ApiError::Unauthorized)?;
        friends.push(Friend {
            user,
            since: Utc::now(),
            sharing: Sharing {
                workouts: true,
                activities: true,
                stats: true,
                personal_records: true,
                photos: true,
            },
        });
    }
    Ok(axum::Json(load_feed(&state, friends, &query).await?))
}

/// The same feed for one friend, limited to what they share
pub async fn friend_feed(
    State(state): State<AppState>,
    auth: Auth,
    Path(user_id): Path<Uuid>,
    Query(query): Query<FeedQuery>,
) -> ApiResult<axum::Json<Page<FeedEntry>>> {
    let friend = access::friend(&state.db, auth.user_id(), user_id).await?;
    Ok(axum::Json(load_feed(&state, vec![friend], &query).await?))
}

async fn load_feed(
    state: &AppState,
    friends: Vec<Friend>,
    query: &FeedQuery,
) -> ApiResult<Page<FeedEntry>> {
    let limit = pagination::clamp_limit(query.limit);
    let before = pagination::decode_cursor(query.cursor.as_deref())?;
    let sharing = |resource| {
        friends
            .iter()
            .filter(|f| f.sharing.allows(resource))
            .map(|f| f.user.id)
            .collect::<Vec<_>>()
    };
    let workout_owners = sharing(Resource::Workouts);
    let activity_owners = sharing(Resource::Activities);
    let photo_owners = sharing(Resource::Photos);

    // Each source is fetched one past the page, so their merge holds every row the page needs
    let mut items: Vec<(Uuid, FeedItem)> = Vec::new();
    if !workout_owners.is_empty() {
        let params = workouts::repo::ListParams {
            status: Some(StatusFilter::Completed),
            before,
            limit: limit + 1,
        };
        let rows = workouts::repo::list(&state.db, &workout_owners, &params).await?;
        let mut photos_by_workout: HashMap<Uuid, Vec<_>> = HashMap::new();
        if !photo_owners.is_empty() {
            let ids: Vec<Uuid> = rows.iter().map(|w| w.id).collect();
            for photo in photos::list_for_workouts(&state.db, &ids, &photo_owners).await? {
                if let Some(workout_id) = photo.workout_id {
                    photos_by_workout
                        .entry(workout_id)
                        .or_default()
                        .push(photo.into());
                }
            }
        }
        items.extend(rows.into_iter().map(|w| {
            let owner = w.user_id;
            let photos = photos_by_workout.remove(&w.id).unwrap_or_default();
            let mut workout: super::model::FriendWorkout = w.into();
            workout.photos = photos;
            (owner, FeedItem::Workout(workout))
        }));
    }
    if !activity_owners.is_empty() {
        let rows =
            activities::repo::list(&state.db, &activity_owners, None, before, limit + 1).await?;
        items.extend(
            rows.into_iter()
                .map(|a| (a.user_id, FeedItem::Activity(a.into()))),
        );
    }
    if !photo_owners.is_empty() {
        let rows =
            photos::list_for_owners(&state.db, &photo_owners, &workout_owners, before, limit + 1)
                .await?;
        items.extend(
            rows.into_iter()
                .map(|(owner, p)| (owner, FeedItem::Photo(p.into()))),
        );
    }
    items.sort_by_key(|(_, item)| std::cmp::Reverse(item.key()));

    let users: HashMap<Uuid, _> = friends.into_iter().map(|f| (f.user.id, f.user)).collect();
    let entries = items
        .into_iter()
        .filter_map(|(owner, item)| {
            users.get(&owner).map(|user| FeedEntry {
                user: user.clone(),
                item,
            })
        })
        .collect();
    Ok(pagination::paginate(entries, limit, |e: &FeedEntry| {
        e.item.key()
    }))
}

/// A friend and what they share, for the profile header
pub async fn profile(
    State(state): State<AppState>,
    auth: Auth,
    Path(user_id): Path<Uuid>,
) -> ApiResult<axum::Json<Friend>> {
    Ok(axum::Json(
        access::friend(&state.db, auth.user_id(), user_id).await?,
    ))
}

pub async fn overview(
    State(state): State<AppState>,
    auth: Auth,
    Path(user_id): Path<Uuid>,
    Query(query): Query<PeriodQuery>,
) -> ApiResult<axum::Json<Overview>> {
    access::can_view(&state.db, auth.user_id(), user_id, Resource::Stats).await?;
    Ok(axum::Json(
        stats::overview_for(&state.db, user_id, &query).await?,
    ))
}

pub async fn records(
    State(state): State<AppState>,
    auth: Auth,
    Path(user_id): Path<Uuid>,
) -> ApiResult<axum::Json<Vec<ExerciseRecord>>> {
    access::can_view(
        &state.db,
        auth.user_id(),
        user_id,
        Resource::PersonalRecords,
    )
    .await?;
    Ok(axum::Json(stats::repo::records(&state.db, user_id).await?))
}

/// A friend's progress photo as JPEG, only while they share photos. The viewer's own photos
/// load the same way, for their entries in a feed that includes them
pub async fn photo_file(
    State(state): State<AppState>,
    auth: Auth,
    Path((user_id, photo_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<FileQuery>,
) -> ApiResult<axum::response::Response> {
    if user_id != auth.user_id() {
        access::can_view(&state.db, auth.user_id(), user_id, Resource::Photos).await?;
    }
    photos::serve_file(&state, user_id, photo_id, &query).await
}
