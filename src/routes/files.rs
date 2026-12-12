use crate::database::files::{add_or_update_file_version, create_base_file_entry, delete_file_versions, get_file_location, get_file_version_size, lock_base_file_entry, move_file_to_folder, update_base_file_info, get_file_info_by_only_id};
use crate::handlers::storage_api::{generate_upload_sessions, build_file_location, generate_download_sessions, generate_wopi_session};
use crate::handlers::access::{authorize_file_access, authorize_folder_access, SharedPermission};
use actix_web::{HttpMessage, HttpRequest, HttpResponse, delete, patch, post, put, web};
use crate::models::files::{FileOpsCallBack, FileOpsRequest, FileOpsType, FileLocation};
use crate::handlers::deletion::{delete_file_and_versions, delete_file_version};
use crate::database::user::{select_server_with_enough_quota, update_quota};
use crate::models::user::{SessionUser, PublicSessionUser};
use crate::database::folders::is_folder_under_parent;
use crate::models::errors::{ApiResponse, AppError};
use crate::state::{AppState, API_SETTINGS};
use uuid::Uuid;


const BASE_FOLDER_PATH: &str = "/data/yfs";


#[post("/upload")]
pub async fn request_file_upload(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
    // Get SessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<SessionUser>().unwrap();

    // TODO: Check the organization-level constraints for file operations (Taken from SSO API)
    // Example: Encryption at rest, File size limits, Allowed file types, etc.
    // Also SSO should only give the available servers list, so that Org level changes do not affect ongoing operations

    let operation_type = FileOpsType::Upload;

    // Validate the file operation request
    file_request.validate(&operation_type, session_user.is_file_versioning_enabled)?;
    session_user.validate_quota(&state.pg_pool, file_request.expected_file_size).await?;

    let file_id = file_request.file_id.unwrap_or(Uuid::new_v4());
    let file_owner_id: Uuid;

    // If file_id is there
    if file_request.file_id.is_some() {
        let file_access = authorize_file_access(
            &state.pg_pool,
            &session_user.user_id,
            &file_request.folder_id,
            &file_id,
            file_request.shared_folder_id,
            file_request.shared_folder_id.map(|_| SharedPermission::Create),
        ).await?;

        // Validate the file operation against the current file information
        file_request.validate_against_info(&operation_type, &file_access.file_info)?;

        // Update the file owner ID based on the existing file information
        file_owner_id = file_access.owner_user_id;
        
        // This is not the first version upload operation
        // Just mark the file as locked
        lock_base_file_entry(
            &state.pg_pool,
            &file_request.folder_id,
            &file_owner_id,
            &file_id,
            true
        ).await?;
    } else {
        let folder_access = authorize_folder_access(
            &state.pg_pool,
            &session_user.user_id,
            &file_request.folder_id,
            file_request.shared_folder_id,
            file_request.shared_folder_id.map(|_| SharedPermission::Create),
        ).await?;
        file_owner_id = folder_access.owner_user_id;

        // Create the file and lock it for the first version upload operation
        create_base_file_entry(
            &state.pg_pool,
            &file_id,
            &file_request.folder_id,
            &file_owner_id,
            &file_request.file_name,
            &file_request.file_info,
            true
        ).await?;
    }

    // Check quota for upload, see if the server has enough storage or not
    let server_info = select_server_with_enough_quota(
        &state.pg_pool,
        &session_user.organization_id,
        file_request.expected_file_size as i64
    ).await?;
    if server_info.is_none() {
        return Err(AppError::Unprocessable("No server with enough quota available, please contact the administrator".into()));
    }
    let server_info = server_info.unwrap();

    // Build the file location URL for the storage server
    let file_location = build_file_location(
        BASE_FOLDER_PATH,
        &session_user.organization_id,
        &file_owner_id,
        &file_id,
        file_request.file_version
    );

    let file_location_struct = FileLocation {
        file_location: file_location.clone(),
        hosted_at: server_info.host_address.clone(),
    };

    let file_storage_api = file_request.generate_api_struct(file_location_struct, file_owner_id, file_id);

    // Generate an upload session for the file with the storage server
    let upload_session_response = generate_upload_sessions(
        &server_info.host_address,
        &server_info.secret_key,
        &serde_json::json!([file_storage_api]),
    ).await?;

    Ok(HttpResponse::Ok().json(upload_session_response))
}


#[post("/create")]
pub async fn callback_file_upload(file_request: web::Json<FileOpsCallBack>, state: web::Data<AppState>) -> ApiResponse {
    // Handle the file upload callback from the storage server
    let file_request = file_request.into_inner();

    // Remove the file lock either on success or failure of the upload
    lock_base_file_entry(
        &state.pg_pool,
        &file_request.folder_id,
        &file_request.owner_id,
        &file_request.file_id,
        false
    ).await?;

    // Add the file version record or replace
    add_or_update_file_version(
        &state.pg_pool,
        &file_request.file_id,
        file_request.file_version,
        &file_request.file_location,
        &file_request.owner_id,
        &file_request.hosted_at,
        file_request.file_size,
        &file_request.metadata,
        &file_request.file_hash,
    ).await?;

    // Update the quota after adding the file version
    update_quota(
        &state.pg_pool,
        &file_request.owner_id,
        &file_request.hosted_at,
        file_request.file_size,
        1
    ).await?;

    Ok(HttpResponse::Ok().finish())
}


#[post("/replace")]
pub async fn callback_file_replace(file_request: web::Json<FileOpsCallBack>, state: web::Data<AppState>) -> ApiResponse {
    // Handle the file replace callback from the storage server
    let file_request = file_request.into_inner();

    // Remove the file lock either on success or failure of the replace operation
    lock_base_file_entry(
        &state.pg_pool,
        &file_request.folder_id,
        &file_request.owner_id,
        &file_request.file_id,
        false
    ).await?;

    // Fetch the existing file version size before replacing it
    let existing_file_version_size = get_file_version_size(
        &state.pg_pool,
        &file_request.owner_id,
        &file_request.file_id,
        file_request.file_version,
    ).await?;

    // How much quota to adjust based on the difference between the new and existing file version sizes
    let quota_adjustment: i64 = file_request.file_size - existing_file_version_size;

    // Add the file version record or replace
    add_or_update_file_version(
        &state.pg_pool,
        &file_request.file_id,
        file_request.file_version,
        &file_request.file_location,
        &file_request.owner_id,
        &file_request.hosted_at,
        file_request.file_size,
        &file_request.metadata,
        &file_request.file_hash,
    ).await?;

    // Update the quota after adding the file version
    update_quota(
        &state.pg_pool,
        &file_request.owner_id,
        &file_request.hosted_at,
        quota_adjustment,
        0
    ).await?;

    Ok(HttpResponse::Ok().finish())
}


#[post("/delete")]
pub async fn callback_file_delete(file_request: web::Json<FileOpsCallBack>, state: web::Data<AppState>) -> ApiResponse {
    // Handle the file delete callback from the storage server
    let file_request = file_request.into_inner();

    // Delete the specified file version from the database
    let (total_deleted_size, total_deleted_count) = delete_file_versions(
        &state.pg_pool,
        &file_request.file_id,
        &[file_request.file_version],
    ).await?;
    
    // Update the quota after deleting the file version
    update_quota(
        &state.pg_pool,
        &file_request.owner_id,
        &file_request.hosted_at,
        -total_deleted_size,
        -total_deleted_count
    ).await?;

    Ok(HttpResponse::Ok().finish())
}


#[post("/download")]
pub async fn request_file_download(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
    // Get SessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<SessionUser>().unwrap();

    let operation_type = FileOpsType::Download;

    // Validate the file operation request
    file_request.validate(&operation_type, session_user.is_file_versioning_enabled)?;

    // File ID should be provided for download operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.user_id,
        &file_request.folder_id,
        &file_id,
        file_request.shared_folder_id,
        file_request.shared_folder_id.map(|_| SharedPermission::Download),
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    let file_location = get_file_location(&state.pg_pool, &file_request.folder_id, &file_id, file_request.file_version).await?;
    if file_location.is_none() {
        return Err(AppError::Gone("File location not found".into()));
    }
    let file_location = file_location.unwrap();
    let hosted_at = file_location.hosted_at.clone();

    let file_storage_api = file_request.generate_api_struct(file_location, file_access.owner_user_id, file_id);

    // Generate a download session for the file with the storage server
    let download_session_response = generate_download_sessions(
        &hosted_at,
        &API_SETTINGS.file_store_api_key,
        &serde_json::json!([file_storage_api]),
    ).await?;

    Ok(HttpResponse::Ok().json(download_session_response))
}


#[patch("/update")]
pub async fn update_file_info(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
    // Get SessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<SessionUser>().unwrap();

    let operation_type = FileOpsType::Download;

    // Validate the file operation request
    file_request.validate(&operation_type, session_user.is_file_versioning_enabled)?;

    // Checks are already done in the validation step so we can safely unwrap the file_id
    let file_id = file_request.file_id.unwrap();

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.user_id,
        &file_request.folder_id,
        &file_id,
        file_request.shared_folder_id,
        file_request.shared_folder_id.map(|_| SharedPermission::Update),
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    // This will only work, if its not locked (if its locked, the update will not be applied)

    // Update only File Name and Replace the file info
    update_base_file_info(
        &state.pg_pool,
        &file_id,
        &file_request.folder_id,
        &file_access.owner_user_id,
        &file_request.file_name,
        &file_request.file_info,
    ).await?;

    Ok(HttpResponse::Ok().finish())
}


#[put("/move/{destination_folder_id}")]
pub async fn move_file(request: HttpRequest, destination_folder_id: web::Path<Uuid>, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
    // Get SessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<SessionUser>().unwrap();

    let operation_type = FileOpsType::Download;

    // Validate the file operation request
    file_request.validate(&operation_type, session_user.is_file_versioning_enabled)?;

    // Checks are already done in the validation step so we can safely unwrap the file_id
    let file_id = file_request.file_id.unwrap();

    // Check if the user has access to the destination folder
    let folder_access = authorize_folder_access(
        &state.pg_pool,
        &session_user.user_id,
        &destination_folder_id,
        file_request.shared_folder_id,
        file_request.shared_folder_id.map(|_| SharedPermission::Move),
    ).await?;

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.user_id,
        &file_request.folder_id,
        &file_id,
        file_request.shared_folder_id,
        file_request.shared_folder_id.map(|_| SharedPermission::Move),
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    // This will only work, if its not locked (if its locked, the update will not be applied)

    // Move the file by updating its folder_id
    move_file_to_folder(
        &state.pg_pool,
        &file_id,
        &file_request.folder_id,
        &destination_folder_id,
        &folder_access.owner_user_id,
    ).await?;

    Ok(HttpResponse::Ok().finish())
}


#[post("/get-info")]
pub async fn get_file_basic_info(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
    // Get SessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<SessionUser>().unwrap();

    let operation_type = FileOpsType::Download;

    // Validate the file operation request
    file_request.validate(&operation_type, session_user.is_file_versioning_enabled)?;

    // File ID should be provided for download operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.user_id,
        &file_request.folder_id,
        &file_id,
        file_request.shared_folder_id,
        file_request.shared_folder_id.map(|_| SharedPermission::Download),
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    Ok(HttpResponse::Ok().json(file_access.file_info))
}


#[post("/wopi/session/create/{to_write}")]
pub async fn create_wopi_session(request: HttpRequest, to_write: web::Path<bool>, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
    // Get SessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<SessionUser>().unwrap();

    // TODO: Check the organization-level constraints for file operations (Taken from SSO API)
    // Example: Encryption at rest, File size limits, Allowed file types, etc.
    // Also SSO should only give the available servers list, so that Org level changes do not affect ongoing operations

    let to_write = to_write.into_inner();
    let operation_type_read = FileOpsType::Download;
    let operation_type_write = if to_write { FileOpsType::Upload } else { FileOpsType::Download };

    // Validate the file operation request for both read and write operations
    // Since a WOPI session will involve both downloading and uploading the file
    file_request.validate(&operation_type_read, session_user.is_file_versioning_enabled)?;
    file_request.validate(&operation_type_write, session_user.is_file_versioning_enabled)?;
    session_user.validate_quota(&state.pg_pool, file_request.expected_file_size * if to_write { 3 } else { 0 }).await?;

    // File ID should be provided for download operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.user_id,
        &file_request.folder_id,
        &file_id,
        file_request.shared_folder_id,
        file_request.shared_folder_id.map(|_| if to_write { SharedPermission::Update } else { SharedPermission::Download }),
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type_read, &file_access.file_info)?;

    let file_location = get_file_location(&state.pg_pool, &file_request.folder_id, &file_id, file_request.file_version).await?;
    if file_location.is_none() {
        return Err(AppError::Gone("File location not found".into()));
    }
    let file_location = file_location.unwrap();

    // Generate an upload session for the file with the storage server
    let upload_session_response = generate_wopi_session(
        &file_location.hosted_at,
        &API_SETTINGS.file_store_api_key,
        &serde_json::json!({
            "file_name": file_request.file_name,
            "file_location": file_location.file_location,
            "server_host": file_location.hosted_at,
            "file_id": file_id,
            "owner_id": file_access.owner_user_id,
            "is_file_versioning_enabled": session_user.is_file_versioning_enabled,
            "latest_file_version": file_access.file_info.available_versions.iter().max().cloned().unwrap_or(1),
            "user_id": session_user.user_id,
            "user_name": &session_user.email,
            "can_write": to_write,
        }),
    ).await?;

    Ok(HttpResponse::Ok().json(upload_session_response))
}


#[delete("/delete/version")]
pub async fn delete_any_file_version(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    // Get SessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<SessionUser>().unwrap();

    // File version should be greater than 1
    if file_request.file_version <= 1 {
        return Err(AppError::BadRequest("File version must be greater than 1 for deletion".into()));
    }

    let operation_type = FileOpsType::Delete;

    // Validate the file operation request
    file_request.validate(&operation_type, session_user.is_file_versioning_enabled)?;

    // File ID should be provided for delete operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.user_id,
        &file_request.folder_id,
        &file_id,
        file_request.shared_folder_id,
        file_request.shared_folder_id.map(|_| SharedPermission::Delete),
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    // Delete the specified file version
    delete_file_version(
        &state.pg_pool,
        file_access.owner_user_id,
        file_id,
        file_request.file_version
    ).await?;

    Ok(HttpResponse::NoContent().finish())
}


#[delete("/delete/file")]
pub async fn delete_full_file(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    // Get SessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<SessionUser>().unwrap();

    let operation_type = FileOpsType::Delete;

    // Validate the file operation request
    file_request.validate(&operation_type, session_user.is_file_versioning_enabled)?;

    // File ID should be provided for delete operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.user_id,
        &file_request.folder_id,
        &file_id,
        file_request.shared_folder_id,
        file_request.shared_folder_id.map(|_| SharedPermission::Delete),
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    // Delete the full file and all its versions
    delete_file_and_versions(
        &state.pg_pool,
        file_access.owner_user_id,
        file_id
    ).await?;

    Ok(HttpResponse::NoContent().finish())
}


#[post("/get-info")]
pub async fn get_public_file_basic_info(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
    // Get PublicSessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<PublicSessionUser>().unwrap();

    if !(session_user.permission_set.can_preview || session_user.permission_set.can_download) {
        return Err(AppError::BadRequest("Insufficient permissions".into()));
    }

    let operation_type = FileOpsType::Download;

    // Validate the file operation request
    file_request.validate(&operation_type, true)?;  // Its ok for public access (to view all versions)

    // File ID should be provided for download operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check if it is only a single file share, else it is a folder share
    if session_user.share_file_target_id.is_some() {
        // Check if both the share_file_target_id and the file_id match
        if session_user.share_file_target_id.unwrap() != file_id {
            return Err(AppError::BadRequest("File ID does not match the share target".into()));
        }

        // No need to do any checks just simply proceed with the public file access
        let file_info = get_file_info_by_only_id(&state.pg_pool, &file_id).await?;
        if file_info.is_none() {
            return Err(AppError::BadRequest("File not found".into()));
        }

        return Ok(HttpResponse::Ok().json(file_info));
    }

    // Just in case we do a check if the session user has a folder share target ID
    if session_user.share_folder_target_id.is_none() {
        return Err(AppError::BadRequest("No folder share target ID found for the session user".into()));
    }
    let shared_folder_id = session_user.share_folder_target_id.unwrap();

    // Check if the shared folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &file_request.folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The requested folder is not under the specified shared folder".into()));
    }

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.created_by,
        &file_request.folder_id,
        &file_id,
        None,
        None,
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    Ok(HttpResponse::Ok().json(file_access.file_info))
}


#[post("/download")]
pub async fn public_file_req_download(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
    // Get PublicSessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<PublicSessionUser>().unwrap();

    if !(session_user.permission_set.can_preview || session_user.permission_set.can_download) {
        return Err(AppError::BadRequest("Insufficient permissions for public file access".into()));
    }

    let operation_type = FileOpsType::Download;

    // Validate the file operation request
    file_request.validate(&operation_type, true)?;  // Its ok for public access (to view all versions)

    // File ID should be provided for download operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    let file_location = get_file_location(&state.pg_pool, &file_request.folder_id, &file_id, file_request.file_version).await?;
    if file_location.is_none() {
        return Err(AppError::Gone("File location not found".into()));
    }
    let file_location = file_location.unwrap();
    let hosted_at = file_location.hosted_at.clone();

    // Check if it is only a single file share, else it is a folder share
    if session_user.share_file_target_id.is_some() {
        if session_user.share_file_target_id.unwrap() != file_id {
            return Err(AppError::BadRequest("File ID does not match the share target".into()));
        }
    }

    // Just in case we do a check if the session user has a folder share target ID
    if session_user.share_folder_target_id.is_none() {
        return Err(AppError::BadRequest("No folder share target ID found for the session user".into()));
    }
    let shared_folder_id = session_user.share_folder_target_id.unwrap();

    // Check if the shared folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &file_request.folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The requested folder is not under the specified shared folder".into()));
    }

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.created_by,
        &file_request.folder_id,
        &file_id,
        None,
        None,
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    let file_storage_api = file_request.generate_api_struct(file_location, session_user.created_by, file_id);

    // Generate a download session for the file with the storage server
    let download_session_response = generate_download_sessions(
        &hosted_at,
        &API_SETTINGS.file_store_api_key,
        &serde_json::json!([file_storage_api]),
    ).await?;

    Ok(HttpResponse::Ok().json(download_session_response))
}


#[delete("/delete/version")]
pub async fn public_delete_any_file_version(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
// Get PublicSessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<PublicSessionUser>().unwrap();

    if !session_user.permission_set.can_delete {
        return Err(AppError::BadRequest("Insufficient permissions for public file deletion".into()));
    }

    // File version should be greater than 1
    if file_request.file_version <= 1 {
        return Err(AppError::BadRequest("File version must be greater than 1 for deletion".into()));
    }

    // It must be a public folder based share only to delete the file version
    if session_user.share_folder_target_id.is_none() {
        return Err(AppError::BadRequest("File deletion is allowed only for public folder based shares".into()));
    }
    let shared_folder_id = session_user.share_folder_target_id.unwrap();    // Safe to unwrap as we have already checked for None

    let operation_type = FileOpsType::Delete;

    // Validate the file operation request
    file_request.validate(&operation_type, true)?;  // Public file deletion always requires file versioning to be enabled

    // File ID should be provided for delete operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check if the shared folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &file_request.folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The requested folder is not under the specified shared folder".into()));
    }

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.created_by,
        &file_request.folder_id,
        &file_id,
        None,
        None,
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    // Delete the specified file version
    delete_file_version(
        &state.pg_pool,
        file_access.owner_user_id,
        file_id,
        file_request.file_version
    ).await?;

    Ok(HttpResponse::NoContent().finish())
}


#[delete("/delete/file")]
pub async fn public_delete_full_file(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
// Get PublicSessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<PublicSessionUser>().unwrap();

    if !session_user.permission_set.can_delete {
        return Err(AppError::BadRequest("Insufficient permissions for public file deletion".into()));
    }

    // It must be a public folder based share only to delete the file version
    if session_user.share_folder_target_id.is_none() {
        return Err(AppError::BadRequest("File deletion is allowed only for public folder based shares".into()));
    }
    let shared_folder_id = session_user.share_folder_target_id.unwrap();    // Safe to unwrap as we have already checked for None

    let operation_type = FileOpsType::Delete;

    // Validate the file operation request
    file_request.validate(&operation_type, true)?;  // Public file deletion always requires file versioning to be enabled

    // File ID should be provided for delete operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check if the shared folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &file_request.folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The requested folder is not under the specified shared folder".into()));
    }

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.created_by,
        &file_request.folder_id,
        &file_id,
        None,
        None,
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    // Delete the full file and all its versions
    delete_file_and_versions(
        &state.pg_pool,
        file_access.owner_user_id,
        file_id
    ).await?;

    Ok(HttpResponse::NoContent().finish())
}


#[post("/wopi/session/create/{to_write}")]
pub async fn public_new_wopi_session(request: HttpRequest, to_write: web::Path<bool>, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> ApiResponse {
// Get PublicSessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<PublicSessionUser>().unwrap();

    // TODO: Check the organization-level constraints for file operations (Taken from SSO API)
    // Example: Encryption at rest, File size limits, Allowed file types, etc.
    // Also SSO should only give the available servers list, so that Org level changes do not affect ongoing operations

    let to_write = to_write.into_inner();
    let operation_type_read = FileOpsType::Download;
    let operation_type_write = if to_write { FileOpsType::Upload } else { FileOpsType::Download };

    // If to_write is true, make sure user has upload permissions
    if to_write && !(session_user.permission_set.can_create || session_user.permission_set.can_update) {
        return Err(AppError::BadRequest("Insufficient permissions for public file upload".into()));
    }

    // Validate the file operation request for both read and write operations
    // Since a WOPI session will involve both downloading and uploading the file
    file_request.validate(&operation_type_read, true)?;
    if to_write && file_request.file_version != 1 {
        file_request.validate(&operation_type_write, true)?;
    }
    // TODO: Validate the user's quota for the requested file operation
    // session_user.validate_quota(&state.pg_pool, file_request.expected_file_size * if to_write { 3 } else { 0 }).await?;

    // It must be a public folder based share only to delete the file version
    if session_user.share_folder_target_id.is_none() {
        return Err(AppError::BadRequest("File operation is allowed only for public folder based shares".into()));
    }
    let shared_folder_id = session_user.share_folder_target_id.unwrap();    // Safe to unwrap as we have already checked for None

    // File ID should be provided for edit or create operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check if the shared folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &file_request.folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The requested folder is not under the specified shared folder".into()));
    }

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.created_by,
        &file_request.folder_id,
        &file_id,
        None,
        None,
    ).await?;

    // Validate the file operation against the current file information
    if to_write && file_request.file_version != 1 {
        file_request.validate_against_info(&operation_type_write, &file_access.file_info)?;
    }
    file_request.validate_against_info(&operation_type_read, &file_access.file_info)?;

    let file_location = get_file_location(&state.pg_pool, &file_request.folder_id, &file_id, file_request.file_version).await?;
    if file_location.is_none() {
        return Err(AppError::Gone("File location not found".into()));
    }
    let file_location = file_location.unwrap();

    // Generate an upload session for the file with the storage server
    let upload_session_response = generate_wopi_session(
        &file_location.hosted_at,
        &API_SETTINGS.file_store_api_key,
        &serde_json::json!({
            "file_name": file_request.file_name,
            "file_location": file_location.file_location,
            "server_host": file_location.hosted_at,
            "file_id": file_id,
            "owner_id": file_access.owner_user_id,
            "is_file_versioning_enabled": true,
            "latest_file_version": file_access.file_info.available_versions.iter().max().cloned().unwrap_or(1),
            "user_id": session_user.created_by,
            "user_name": &session_user.share_id,
            "can_write": to_write,
        }),
    ).await?;

    Ok(HttpResponse::Ok().json(upload_session_response))
}


#[patch("/update")]
pub async fn public_update_file_info(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
// Get PublicSessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<PublicSessionUser>().unwrap();

    if !session_user.permission_set.can_update {
        return Err(AppError::BadRequest("Insufficient permissions for public file update".into()));
    }

    // It must be a public folder based share only to update the file info
    if session_user.share_folder_target_id.is_none() {
        return Err(AppError::BadRequest("File update is allowed only for public folder based shares".into()));
    }
    let shared_folder_id = session_user.share_folder_target_id.unwrap();    // Safe to unwrap as we have already checked for None

    let operation_type = FileOpsType::Download;

    // Validate the file operation request
    file_request.validate(&operation_type, true)?;  // Public file deletion always requires file versioning to be enabled

    // File ID should be provided for delete operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check if the shared folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &file_request.folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The requested folder is not under the specified shared folder".into()));
    }

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.created_by,
        &file_request.folder_id,
        &file_id,
        None,
        None,
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    // This will only work, if its not locked (if its locked, the update will not be applied)

    // Update only File Name and Replace the file info
    update_base_file_info(
        &state.pg_pool,
        &file_id,
        &file_request.folder_id,
        &file_access.owner_user_id,
        &file_request.file_name,
        &file_request.file_info,
    ).await?;

    Ok(HttpResponse::Ok().finish())
}


#[put("/move/{destination_folder_id}")]
pub async fn public_move_file(request: HttpRequest, destination_folder_id: web::Path<Uuid>, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
// Get PublicSessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<PublicSessionUser>().unwrap();
    let new_destination_folder_id = destination_folder_id.into_inner();

    if !(session_user.permission_set.can_update || session_user.permission_set.can_create) {
        return Err(AppError::BadRequest("Insufficient permissions for public file move".into()));
    }

    // It must be a public folder based share only to update the file info
    if session_user.share_folder_target_id.is_none() {
        return Err(AppError::BadRequest("File move is allowed only for public folder based shares".into()));
    }
    let shared_folder_id = session_user.share_folder_target_id.unwrap();    // Safe to unwrap as we have already checked for None

    let operation_type = FileOpsType::Download;

    // Validate the file operation request
    file_request.validate(&operation_type, true)?;  // Public file deletion always requires file versioning to be enabled

    // File ID should be provided for delete operations
    let file_id = file_request.file_id.unwrap();    // Checks are already done in the validation step

    // Check if the shared folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &file_request.folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The requested folder is not under the specified shared folder".into()));
    }

    // Check if the new destination folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &new_destination_folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The destination folder is not under the specified shared folder".into()));
    }

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.created_by,
        &file_request.folder_id,
        &file_id,
        None,
        None,
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    // This will only work, if its not locked (if its locked, the update will not be applied)

    // Move the file by updating its folder_id
    move_file_to_folder(
        &state.pg_pool,
        &file_id,
        &file_request.folder_id,
        &new_destination_folder_id,
        &session_user.created_by,
    ).await?;

    Ok(HttpResponse::Ok().finish())
}


#[post("/upload")]
pub async fn public_request_file_upload(request: HttpRequest, file_request: web::Json<FileOpsRequest>, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
// Get PublicSessionUser from request extensions
    let ext = request.extensions();
    let session_user = ext.get::<PublicSessionUser>().unwrap();

    // TODO: Check the organization-level constraints for file operations (Taken from SSO API)
    // Example: Encryption at rest, File size limits, Allowed file types, etc.
    // Also SSO should only give the available servers list, so that Org level changes do not affect ongoing operations

    if !session_user.permission_set.can_create {
        return Err(AppError::BadRequest("Insufficient permissions for public file upload".into()));
    }

    // It must be a public folder based share only to update the file info
    if session_user.share_folder_target_id.is_none() {
        return Err(AppError::BadRequest("File update is allowed only for public folder based shares".into()));
    }
    let shared_folder_id = session_user.share_folder_target_id.unwrap();    // Safe to unwrap as we have already checked for None

    let operation_type = FileOpsType::Upload;

    // Validate the file operation request
    file_request.validate(&operation_type, true)?;  // Public file deletion always requires file versioning to be enabled
    // TODO: Validate the user's quota before allowing the file upload
    // session_user.validate_quota(&state.pg_pool, file_request.expected_file_size).await?;

    // File ID should be provided for delete operations
    let file_id = file_request.file_id.unwrap_or_else(|| Uuid::new_v4());

    // Check if the shared folder is under the specified shared folder
    if !is_folder_under_parent(&state.pg_pool, &file_request.folder_id, &shared_folder_id).await? {
        return Err(AppError::BadRequest("The requested folder is not under the specified shared folder".into()));
    }

    // Check file access permissions for the requested file
    let file_access = authorize_file_access(
        &state.pg_pool,
        &session_user.created_by,
        &file_request.folder_id,
        &file_id,
        None,
        None,
    ).await?;

    // Validate the file operation against the current file information
    file_request.validate_against_info(&operation_type, &file_access.file_info)?;

    if file_request.file_id.is_some() {
        // This is not the first version upload operation
        // Just mark the file as locked
        lock_base_file_entry(
            &state.pg_pool,
            &file_request.folder_id,
            &file_access.owner_user_id,
            &file_id,
            true
        ).await?;
    } else {
        // Create the file and lock it for the first version upload operation
        create_base_file_entry(
            &state.pg_pool,
            &file_id,
            &file_request.folder_id,
            &file_access.owner_user_id,
            &file_request.file_name,
            &file_request.file_info,
            true
        ).await?;
    }

    // Check quota for upload, see if the server has enough storage or not
    let server_info = select_server_with_enough_quota(
        &state.pg_pool,
        &session_user.organization_id,
        file_request.expected_file_size as i64
    ).await?;
    if server_info.is_none() {
        return Err(AppError::Unprocessable("No server with enough quota available, please contact the administrator".into()));
    }
    let server_info = server_info.unwrap();

    // Build the file location URL for the storage server
    let file_location = build_file_location(
        BASE_FOLDER_PATH,
        &session_user.organization_id,
        &file_access.owner_user_id,
        &file_id,
        file_request.file_version
    );

    let file_location_struct = FileLocation {
        file_location: file_location.clone(),
        hosted_at: server_info.host_address.clone(),
    };

    let file_storage_api = file_request.generate_api_struct(file_location_struct, file_access.owner_user_id, file_id);

    // Generate an upload session for the file with the storage server
    let upload_session_response = generate_upload_sessions(
        &server_info.host_address,
        &server_info.secret_key,
        &serde_json::json!([file_storage_api]),
    ).await?;

    Ok(HttpResponse::Ok().json(upload_session_response))
}
