//! 应用层（L3）：状态管理、扫描 / 取关编排、报告与本地 HTTP 服务。依赖领域层、基础设施层与基础层。
pub mod report;
pub mod scanner;
pub mod server;
pub mod state;
pub mod unfollow;
