pub mod channels;

use axum::{
    Extension, Json,
    extract::{Path, State},
};

use crate::state::AppState;
use gilvave_core::{
    dto::{servers::*, users::auth::Claims},
    error::CoreError,
    ids::ServerId,
};

pub async fn get_user_servers(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<Vec<ServerSmallPart>>, CoreError> {
    let servers = state.servers.retrieve_user_servers(claims.sub).await?;
    Ok(Json(servers))
}

pub async fn get_server_by_id(
    Path(server_id): Path<ServerId>,
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<Server>, CoreError> {
    Ok(Json(state.servers.get_by_id(server_id, claims.sub).await?))
}

pub async fn get_public_servers(
    Path(page): Path<i64>,
    State(state): State<AppState>,
) -> Result<Json<(Vec<Server>, bool)>, CoreError> {
    Ok(Json(state.servers.get_public((page - 1) * 20).await?))
}

pub async fn create_server(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(info): Json<ServerCreateInfo>,
) -> Result<Json<Server>, CoreError> {
    Ok(Json(state.servers.create(info, claims.sub).await?))
}

/*
Если публичный сервер:
    юзер нажал кнопку -> отправил ид сервера -> юзер добавился на сервер
Если по ссылке приглашению:
    юзер перешел по ссылке -> проверить валидность ссылки (например, секретного токена) ->
    если секретный токен не истек или не удален -> добавить юзера
*/
pub async fn join_public(
    Path(server_id): Path<ServerId>,
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<(), CoreError> {
    state
        .servers
        .add_user(JoinInfo {
            server_id,
            user_id: claims.sub,
        })
        .await?;
    Ok(())
}

pub async fn get_members(
    Path(server_id): Path<ServerId>,
    State(state): State<AppState>,
) -> Result<Json<Vec<MemberView>>, CoreError> {
    Ok(Json(state.servers.get_members(server_id).await?))
}

pub async fn update_server(
    Path(server_id): Path<ServerId>,
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(info): Json<UpdateServerInfo>,
) -> Result<Json<Server>, CoreError> {
    if !state.servers.is_user_owned(claims.sub, server_id).await? {
        return Err(CoreError::Forbidden(
            "Only the server owner can modify server settings".to_string(),
        ));
    }
    Ok(Json(
        state.servers.update(server_id, claims.sub, info).await?,
    ))
}
