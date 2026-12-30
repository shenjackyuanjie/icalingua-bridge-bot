//! 业务动作及结果转换，不参与协议读循环和实例管理。
use super::*;
use serde::de::DeserializeOwned;
use serde_json::Value;

impl HostClient {
    pub async fn send_message(&self, message: SendMessage) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SendMessage { req_id, message })
            .await?;
        Ok(())
    }

    pub async fn get_nt_pic_url(&self, file_id: impl Into<String>) -> Result<String, SdkError> {
        let file_id = file_id.into();
        let response = self
            .request(|req_id| PluginToHost::GetNtPicUrl { req_id, file_id })
            .await?;
        response
            .result
            .as_ref()
            .and_then(|result| result.get("url"))
            .and_then(|url| url.as_str())
            .map(str::to_owned)
            .ok_or(SdkError::InvalidResponse("get_nt_pic_url"))
    }

    pub async fn set_group_ban(
        &self,
        room_id: i64,
        user_id: i64,
        duration: u64,
    ) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SetGroupBan {
            req_id,
            room_id,
            user_id,
            duration,
        })
        .await?;
        Ok(())
    }

    pub async fn send_room_sign_in(&self, room_id: i64) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SendRoomSignIn { req_id, room_id })
            .await?;
        Ok(())
    }

    pub async fn delete_message(
        &self,
        room_id: i64,
        msg_id: impl Into<String>,
    ) -> Result<(), SdkError> {
        let msg_id = msg_id.into();
        self.request(|req_id| PluginToHost::DeleteMessage {
            req_id,
            room_id,
            msg_id,
        })
        .await?;
        Ok(())
    }

    pub async fn send_poke(&self, room_id: i64, user_id: i64) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SendPoke {
            req_id,
            room_id,
            user_id,
        })
        .await?;
        Ok(())
    }

    pub async fn fetch_messages(
        &self,
        room_id: i64,
        options: Option<Value>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::FetchMessages {
                req_id,
                room_id,
                options,
            })
            .await?;
        parse_messages_response(response, "fetch_messages")
    }

    pub async fn search_messages(
        &self,
        room_id: i64,
        keyword: impl Into<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.search_messages_with(room_id, keyword, 0, None, None, None)
            .await
    }

    pub async fn search_messages_with(
        &self,
        room_id: i64,
        keyword: impl Into<String>,
        offset: usize,
        sender_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let keyword = keyword.into();
        let response = self
            .request(|req_id| PluginToHost::SearchMessages {
                req_id,
                room_id,
                keyword,
                offset,
                sender_id,
                start_time,
                end_time,
            })
            .await?;
        parse_messages_response(response, "search_messages")
    }

    pub async fn query_host_status(&self) -> Result<HostStatus, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::QueryHostStatus { req_id })
            .await?;
        parse_object_response(response, "query_host_status")
    }

    pub async fn get_group_members(&self, room_id: i64) -> Result<Vec<GroupMember>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetGroupMembers { req_id, room_id })
            .await?;
        parse_array_field(response, "members", "get_group_members")
    }

    pub async fn get_muted_group_members(
        &self,
        room_id: i64,
    ) -> Result<Vec<GroupMember>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetMutedGroupMembers { req_id, room_id })
            .await?;
        parse_array_field(response, "members", "get_muted_group_members")
    }

    pub async fn get_friends(&self) -> Result<Vec<Value>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetFriends { req_id })
            .await?;
        parse_array_field(response, "friends", "get_friends")
    }

    pub async fn get_groups(&self) -> Result<Vec<Value>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetGroups { req_id })
            .await?;
        parse_array_field(response, "groups", "get_groups")
    }

    pub async fn get_system_messages(&self) -> Result<Value, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetSystemMessages { req_id })
            .await?;
        response
            .result
            .filter(Value::is_object)
            .ok_or(SdkError::InvalidResponse("get_system_messages"))
    }

    pub async fn get_forward_messages(
        &self,
        res_id: impl Into<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        self.get_forward_messages_with(res_id, None).await
    }

    pub async fn get_forward_messages_with(
        &self,
        res_id: impl Into<String>,
        file_name: Option<String>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let res_id = res_id.into();
        let response = self
            .request(|req_id| PluginToHost::GetForwardMessages {
                req_id,
                res_id,
                file_name,
            })
            .await?;
        parse_messages_response(response, "get_forward_messages")
    }

    pub async fn fetch_messages_by_sender(
        &self,
        room_id: i64,
        sender_id: i64,
        offset: usize,
        snapshot_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::FetchMessagesBySender {
                req_id,
                room_id,
                sender_id,
                offset,
                snapshot_time,
            })
            .await?;
        parse_messages_response(response, "fetch_messages_by_sender")
    }

    pub async fn fetch_messages_around(
        &self,
        room_id: i64,
        msg_id: impl Into<String>,
        before: usize,
        after: usize,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let msg_id = msg_id.into();
        let response = self
            .request(|req_id| PluginToHost::FetchMessagesAround {
                req_id,
                room_id,
                msg_id,
                before,
                after,
            })
            .await?;
        parse_messages_response(response, "fetch_messages_around")
    }

    pub async fn fetch_image_messages(
        &self,
        room_id: i64,
        offset: usize,
        end_time: Option<i64>,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::FetchImageMessages {
                req_id,
                room_id,
                offset,
                end_time,
            })
            .await?;
        parse_messages_response(response, "fetch_image_messages")
    }

    pub async fn get_loaded_messages(
        &self,
        room_id: i64,
        limit: usize,
    ) -> Result<Vec<NewMessage>, SdkError> {
        let response = self
            .request(|req_id| PluginToHost::GetLoadedMessages {
                req_id,
                room_id,
                limit,
            })
            .await?;
        parse_messages_response(response, "get_loaded_messages")
    }

    pub async fn handle_request(
        &self,
        request_type: impl Into<String>,
        flag: impl Into<String>,
        accept: bool,
    ) -> Result<(), SdkError> {
        let request_type = request_type.into();
        let flag = flag.into();
        self.request(|req_id| PluginToHost::HandleRequest {
            req_id,
            request_type,
            flag,
            accept,
        })
        .await?;
        Ok(())
    }

    pub async fn report_read(&self, message_id: impl Into<String>) -> Result<(), SdkError> {
        let message_id = message_id.into();
        self.request(|req_id| PluginToHost::ReportRead { req_id, message_id })
            .await?;
        Ok(())
    }

    pub async fn send_merged_forward(
        &self,
        room_id: i64,
        nodes: Value,
        dm: Option<bool>,
        origin: Option<i64>,
    ) -> Result<(), SdkError> {
        self.request(|req_id| PluginToHost::SendMergedForward {
            req_id,
            room_id,
            nodes,
            dm,
            origin,
        })
        .await?;
        Ok(())
    }
}

fn parse_messages_response(
    response: Response,
    action: &'static str,
) -> Result<Vec<NewMessage>, SdkError> {
    parse_array_field(response, "messages", action)
}

fn parse_array_field<T: DeserializeOwned>(
    response: Response,
    field: &str,
    action: &'static str,
) -> Result<Vec<T>, SdkError> {
    let value = response
        .result
        .as_ref()
        .and_then(|result| result.get(field))
        .filter(|value| value.is_array())
        .ok_or(SdkError::InvalidResponse(action))?;
    Ok(serde_json::from_value(value.clone())?)
}

fn parse_object_response<T: DeserializeOwned>(
    response: Response,
    action: &'static str,
) -> Result<T, SdkError> {
    let value = response
        .result
        .filter(Value::is_object)
        .ok_or(SdkError::InvalidResponse(action))?;
    Ok(serde_json::from_value(value)?)
}
