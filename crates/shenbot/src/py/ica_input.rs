//! Python 侧实时候选消息的 JSON 视图，复用共享快照逻辑。

use ica_ext_sdk::MessageCandidate;
use serde_json::Value;

pub(crate) fn to_json_value(candidate: &MessageCandidate) -> Value {
    serde_json::to_value(candidate).expect("MessageCandidate 序列化为 JSON 不应失败")
}
