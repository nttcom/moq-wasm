use std::sync::Arc;

use object_store::{
    ObjectStore, ObjectStoreExt, PutPayload, UpdateVersion, memory::InMemory, path::Path,
};
use serde_json::Value;

use crate::{app::App, store::RegistryStore};

const OBJECT: &str = "registry.json";

pub(crate) struct FakeRegistry {
    store: Arc<dyn ObjectStore>,
}

impl FakeRegistry {
    pub(crate) fn run() -> Self {
        Self {
            store: Arc::new(InMemory::new()),
        }
    }

    pub(crate) fn store(&self) -> RegistryStore {
        RegistryStore::from_object_store(self.store.clone(), OBJECT).unwrap()
    }

    pub(crate) async fn put(&self, body: &Value) {
        self.store
            .put(
                &Path::from(OBJECT),
                PutPayload::from(serde_json::to_vec(body).unwrap()),
            )
            .await
            .unwrap();
    }

    pub(crate) async fn body(&self) -> Value {
        let object = self.store.get(&Path::from(OBJECT)).await.unwrap();
        serde_json::from_slice(&object.bytes().await.unwrap()).unwrap()
    }

    pub(crate) async fn generation(&self) -> UpdateVersion {
        let meta = self.store.head(&Path::from(OBJECT)).await.unwrap();
        UpdateVersion {
            e_tag: meta.e_tag,
            version: meta.version,
        }
    }
}

pub(crate) fn app(app_id: &str, sub: Option<&str>) -> App {
    App {
        app_id: app_id.into(),
        name: None,
        secret: format!("{app_id}-secret"),
        is_relay: false,
        sub: sub.map(Into::into),
        created_at: None,
        rotated_at: None,
        phone: None,
        stream_keys: Vec::new(),
    }
}
