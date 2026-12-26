//! S3: presigned GET URLs for recordings and voicemail audio (ring-media uploads them), and the
//! archive older recordings are in.

use std::time::Duration;

use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::types::{GlacierJobParameters, RestoreRequest, StorageClass, Tier};
use ring_proto::Time;

const URL_TTL: Duration = Duration::from_secs(10 * 60);
/// A recording brought back from the archive plays this long.
const RESTORED_DAYS: i32 = 7;

/// Where a stored object is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kept {
    /// It downloads now. `until`: this is a copy from the archive, which goes again then.
    Available {
        until: Option<Time>,
    },
    Archived,
    Restoring,
    Missing,
}

#[derive(Clone)]
pub struct S3 {
    client: aws_sdk_s3::Client,
    bucket: String,
}

impl S3 {
    pub async fn new(bucket: &str, region: &str) -> S3 {
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region.to_string()))
            .load()
            .await;
        // A stand-in for S3 answers on one address for every bucket.
        let stand_in = ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]
            .iter()
            .any(|name| std::env::var(name).is_ok_and(|url| !url.trim().is_empty()));
        let config = aws_sdk_s3::config::Builder::from(&config)
            .force_path_style(stand_in)
            .build();
        S3 {
            client: aws_sdk_s3::Client::from_conf(config),
            bucket: bucket.to_string(),
        }
    }

    /// A URL that downloads `key` for the next 10 minutes.
    pub async fn presign_get(&self, key: &str) -> Result<(String, Time), String> {
        let presigning = PresigningConfig::expires_in(URL_TTL).map_err(|e| e.to_string())?;
        let request = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .presigned(presigning)
            .await
            .map_err(|e| {
                format!(
                    "presign failed: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&e)
                )
            })?;
        let expires =
            Time(chrono::Utc::now() + chrono::Duration::from_std(URL_TTL).unwrap_or_default());
        Ok((request.uri().to_string(), expires))
    }

    pub async fn kept(&self, key: &str) -> Result<Kept, String> {
        let object = match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(object) => object,
            Err(e) if e.as_service_error().is_some_and(|e| e.is_not_found()) => {
                return Ok(Kept::Missing);
            }
            Err(e) => {
                return Err(format!(
                    "lookup failed: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&e)
                ));
            }
        };
        let archived = matches!(
            object.storage_class(),
            Some(StorageClass::DeepArchive | StorageClass::Glacier)
        );
        Ok(match object.restore() {
            _ if !archived => Kept::Available { until: None },
            Some(restore) if restore.contains("ongoing-request=\"false\"") => Kept::Available {
                until: crate::recordings::restored_until(restore),
            },
            Some(_) => Kept::Restoring,
            None => Kept::Archived,
        })
    }

    /// Asks for an archived object back. It is there within 12 hours, for a week.
    pub async fn restore(&self, key: &str) -> Result<(), String> {
        let request = RestoreRequest::builder()
            .days(RESTORED_DAYS)
            .glacier_job_parameters(
                GlacierJobParameters::builder()
                    .tier(Tier::Standard)
                    .build()
                    .map_err(|e| e.to_string())?,
            )
            .build();
        let result = self
            .client
            .restore_object()
            .bucket(&self.bucket)
            .key(key)
            .restore_request(request)
            .send()
            .await;
        match result {
            Ok(_) => Ok(()),
            // Someone else asked a moment ago.
            Err(e)
                if e.as_service_error()
                    .and_then(|e| e.meta().code())
                    .is_some_and(|code| code == "RestoreAlreadyInProgress") =>
            {
                Ok(())
            }
            Err(e) => Err(format!(
                "restore failed: {}",
                aws_sdk_s3::error::DisplayErrorContext(&e)
            )),
        }
    }

    /// The keys that begin with `prefix`, at most a thousand of them.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>, String> {
        let found = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .send()
            .await
            .map_err(|e| {
                format!(
                    "list failed: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&e)
                )
            })?;
        Ok(found
            .contents()
            .iter()
            .filter_map(|object| object.key().map(String::from))
            .collect())
    }

    /// Deletes one object. One that is not there counts as deleted.
    pub async fn delete(&self, key: &str) -> Result<(), String> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| {
                format!(
                    "delete failed: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&e)
                )
            })
    }
}

#[cfg(test)]
impl S3 {
    /// The stand-in for S3 that `RING_TEST_S3_ENDPOINT` names. `None`, with a message, without one.
    pub async fn stand_in() -> Option<S3> {
        let Ok(endpoint) = std::env::var("RING_TEST_S3_ENDPOINT") else {
            eprintln!("skipped: RING_TEST_S3_ENDPOINT names no S3 to test against");
            return None;
        };
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .build();
        Some(S3 {
            client: aws_sdk_s3::Client::from_conf(config),
            bucket: "ring-test".into(),
        })
    }

    pub async fn put(&self, key: &str) {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(b"audio".to_vec().into())
            .send()
            .await
            .expect("stored a test file");
    }
}
