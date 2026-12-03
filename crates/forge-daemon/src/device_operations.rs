//! Serialize capture/script transitions for one physical device, without
//! making a slow encoder block independent devices. Stop-all takes the
//! exclusive inventory barrier.
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

#[derive(Default)]
pub(crate) struct DeviceOperations {
    all: RwLock<()>,
    devices: std::sync::Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

pub(crate) struct DeviceOperationGuard<'a> {
    _device: OwnedMutexGuard<()>,
    _all: RwLockReadGuard<'a, ()>,
}

impl DeviceOperations {
    pub(crate) async fn device(&self, key: &str) -> DeviceOperationGuard<'_> {
        let all = self.all.read().await;
        let lock = {
            let mut devices = self.devices.lock().unwrap();
            devices.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = devices.get(key).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(Mutex::new(()));
                devices.insert(key.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        DeviceOperationGuard {
            _device: lock.lock_owned().await,
            _all: all,
        }
    }

    pub(crate) async fn all(&self) -> RwLockWriteGuard<'_, ()> {
        self.all.write().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn independent_devices_are_concurrent_but_stop_all_is_exclusive() {
        let operations = DeviceOperations::default();
        let a = operations.device("a").await;
        let b = tokio::time::timeout(Duration::from_millis(100), operations.device("b"))
            .await
            .expect("different devices must not block one another");
        assert!(
            tokio::time::timeout(Duration::from_millis(10), operations.device("a"))
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(10), operations.all())
                .await
                .is_err()
        );
        drop((a, b));
        let all = operations.all().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), operations.device("a"))
                .await
                .is_err()
        );
        drop(all);
        let _a = operations.device("a").await;
    }
}
