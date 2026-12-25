//! Built against the archived release by test-storage-compat.sh. This file
//! deliberately uses only that release's public client API.
use fsync_client::{
    HostError, IdTokenSource, PutSource, SignUpOutcome, SpaceId, SpaceStatus, Sync, SyncConfig,
};
use fsync_client_native::native_host;
use fsync_e2e::env::{CLIENT_ID, NAMESPACE, confirm_ceremony};
use std::{env, fs};

struct Tokens;
impl IdTokenSource for Tokens {
    async fn id_token(&self, _: bool) -> Result<String, HostError> {
        Ok(fs::read_to_string("token").unwrap())
    }
}

fn main() {
    fsync_e2e::run_local(async {
        let url = env::var("TEST_ORIGIN").unwrap();
        assert!(url.starts_with("http://127.0.0.1:"));
        let mut cfg = SyncConfig::new(url, NAMESPACE, CLIENT_ID, "old client");
        cfg.allow_http = true;
        cfg.policy.use_realtime = false;
        let sync = Sync::open(cfg, native_host("store").unwrap().with_id_tokens(Tokens))
            .await
            .unwrap();
        if let Ok(space) = env::var("TEST_PLAINTEXT") {
            let new = SpaceId::from_hex(&space).unwrap();
            sync.flush().await.unwrap();
            let clear = sync.space_by_id(new).await.unwrap();
            assert!(
                matches!(
                    clear.status(),
                    SpaceStatus::Faulted(_) | SpaceStatus::UnsupportedEngine
                ),
                "unexpected profile status {:?}",
                clear.status()
            );
            assert!(clear.node("/public").await.is_err());
            assert!(
                clear
                    .put("/wrong", PutSource::Bytes(vec![1]), Default::default())
                    .await
                    .is_err()
            );
            let old = sync.space("original").await.unwrap();
            let file = old.node("/private").await.unwrap().unwrap();
            assert_eq!(file.read_all().await.unwrap(), b"from updated client");
            file.write(
                PutSource::Bytes(b"legacy still works".to_vec()),
                Default::default(),
            )
            .await
            .unwrap();
            sync.flush().await.unwrap();
        } else {
            assert!(matches!(
                sync.sign_up().await.unwrap(),
                SignUpOutcome::Created { .. }
            ));
            let ceremony = sync.master_key_ceremony().unwrap();
            fs::write("recovery", &ceremony.text).unwrap();
            confirm_ceremony(&sync).await;
            let old = sync.space("original").await.unwrap();
            old.put(
                "/private",
                PutSource::Bytes(b"from original client".to_vec()),
                Default::default(),
            )
            .await
            .unwrap();
            sync.flush().await.unwrap();
        }
    });
}
