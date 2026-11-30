//! xz-core: 配置模型、错误类型、音频参数等共享内核。
//!
//! 对应上游 xiaozhi-server 的 `config/` 与 `core/utils/` 中的通用部分。
//! 原则：本 crate 不依赖网络、不依赖具体 provider 实现，只放可被任意层复用的纯逻辑。

pub mod audio;
pub mod config;
pub mod error;

pub use error::{Error, Result};
