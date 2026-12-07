//! Read-only tests against real AWS; ignored by default. Run with
//! `cargo test -p s3ops-core --test live_aws -- --ignored` and these variables set:
//! `S3OPS_TEST_ACCESS_KEY`, `S3OPS_TEST_SECRET_KEY`, `S3OPS_TEST_BUCKET`, `S3OPS_TEST_REGION`.

use s3ops_core::config::{Account, AccountKind, DEFAULT_REGION, Settings};
use s3ops_core::s3::{Matcher, PropValue, S3Session, UrlStatus};
use s3ops_core::secrets::Credentials;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn session() -> S3Session {
    // Default region us-east-1: buckets elsewhere must still work (BKT-3).
    let account = Account::new("live", AccountKind::AmazonS3);
    assert_eq!(account.region, DEFAULT_REGION);
    let creds = Credentials::new(env("S3OPS_TEST_ACCESS_KEY"), env("S3OPS_TEST_SECRET_KEY"));
    S3Session::new(account, Settings::default(), creds)
}

#[test]
#[ignore = "needs AWS credentials in S3OPS_TEST_*"]
fn live_list_buckets_and_pages_across_regions() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let s = session();
    let bucket = env("S3OPS_TEST_BUCKET");

    let buckets = rt.block_on(s.list_buckets()).unwrap();
    assert!(buckets.iter().any(|b| b.name == bucket), "{bucket} not listed");
    assert!(buckets.windows(2).all(|w| w[0].name <= w[1].name));

    assert_eq!(rt.block_on(s.bucket_region(&bucket)).unwrap(), env("S3OPS_TEST_REGION"));

    let p1 = rt.block_on(s.list_page(&bucket, "", None, 100)).unwrap();
    assert!(!p1.is_empty());
    assert!(p1.len() <= 100);
    if let Some(token) = p1.next_token.clone() {
        let p2 = rt.block_on(s.list_page(&bucket, "", Some(token), 100)).unwrap();
        assert!(p2.folders.iter().all(|f| !p1.folders.contains(f)));
    }

    // Bucket properties: every row is present; region is the real one.
    let props = rt.block_on(s.bucket_props(&bucket)).unwrap();
    assert_eq!(props.len(), 11);
    assert_eq!(props[0].1, PropValue::Value(env("S3OPS_TEST_REGION")));
    for (label, value) in &props {
        assert!(!matches!(value, PropValue::Error(_)), "{label}: {value:?}");
    }

    // First object found by a recursive search drives head, URL and presign checks.
    let mut found = None;
    let matcher = Matcher::new("*").unwrap();
    rt.block_on(s.search(&bucket, "", &matcher, 1, |c| {
        found = found.take().or_else(|| c.matches.first().cloned())
    }))
    .unwrap();
    let object = found.expect("bucket has at least one object");

    let head = rt.block_on(s.head_object(&bucket, &object.key)).unwrap();
    let length = object.size.to_string();
    assert!(head.headers.iter().any(|(k, v)| k == "content-length" && *v == length));

    let urls = rt.block_on(s.web_urls(&bucket, vec![object.key.clone()])).unwrap();
    assert!(urls[0].url.starts_with(&format!(
        "https://{bucket}.s3.{}.amazonaws.com/",
        env("S3OPS_TEST_REGION")
    )));
    assert!(
        matches!(urls[0].status, UrlStatus::Public | UrlStatus::NotPublic),
        "{:?}",
        urls[0]
    );

    let presigned = rt.block_on(s.presign_get(&bucket, &object.key, 300)).unwrap();
    let body = rt.block_on(async { reqwest::get(&presigned).await.unwrap().bytes().await.unwrap() });
    assert_eq!(body.len() as u64, object.size);

    // Descend into the first folder.
    if let Some(folder) = p1.folders.first() {
        let sub = rt.block_on(s.list_page(&bucket, folder, None, 100)).unwrap();
        assert!(sub.folders.iter().all(|f| f.starts_with(folder.as_str())));
        assert!(sub.objects.iter().all(|o| o.key.starts_with(folder.as_str())));
    }
}
