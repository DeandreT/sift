use std::io::Read as _;
use std::path::PathBuf;

use sift_mgmt::transfer::{
    ImportPolicy, ImportReceipt, NamespaceExport, apply_reviewed_import, review_import,
};

use super::{SharedState, management_client_at_generation};
use crate::{BackendError, NamespaceId, RequestId, ReviewedNamespaceFile};

const MAX_IMPORT_BYTES: u64 = 16 * 1024 * 1024;

pub(super) async fn review(
    state: &SharedState,
    ns: NamespaceId,
    generation: RequestId,
    path: PathBuf,
    policy: ImportPolicy,
) -> Result<ReviewedNamespaceFile, BackendError> {
    let client = management_client_at_generation(state, ns, Some(generation)).await?;
    let contents = read_file(path.clone()).await?;
    let data: NamespaceExport =
        serde_json::from_slice(&contents).map_err(|error| BackendError::new(error.to_string()))?;
    let review = review_import(&client, &data, policy).await?;
    Ok(ReviewedNamespaceFile {
        ns,
        generation,
        path,
        contents,
        review,
    })
}

pub(super) async fn apply(
    state: &SharedState,
    reviewed: ReviewedNamespaceFile,
) -> Result<ImportReceipt, BackendError> {
    if read_file(reviewed.path).await? != reviewed.contents {
        return Err(BackendError::new(
            "The import file changed. Start a fresh review.",
        ));
    }
    let client =
        management_client_at_generation(state, reviewed.ns, Some(reviewed.generation)).await?;
    apply_reviewed_import(&client, reviewed.review, None)
        .await
        .map_err(Into::into)
}

async fn read_file(path: PathBuf) -> Result<Vec<u8>, BackendError> {
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path)
            .map_err(|_| BackendError::new("Could not open the namespace import file."))?;
        let mut contents = Vec::new();
        file.take(MAX_IMPORT_BYTES + 1)
            .read_to_end(&mut contents)
            .map_err(|_| BackendError::new("Could not read the namespace import file."))?;
        if contents.len() as u64 > MAX_IMPORT_BYTES {
            return Err(BackendError::new(
                "Namespace import files are limited to 16 MiB.",
            ));
        }
        Ok(contents)
    })
    .await
    .map_err(|_| BackendError::new("Reading the namespace import file stopped unexpectedly."))?
}
