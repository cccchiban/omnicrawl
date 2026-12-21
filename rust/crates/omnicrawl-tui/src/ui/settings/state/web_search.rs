//! 联网搜索页：默认引擎 + 各接口型引擎凭据的独立一级设置页。
//!
//! 它原先是工具页里的一行入口（`Enter` 才进表单）；既然设置项本身与工具开关无关，
//! 就与其余表单页同构：左栏一项、右栏一页，草稿从配置投影起步。

use super::*;

/// 联网搜索页的草稿：默认引擎 + 各凭据明文（未配置为空串）。
///
/// 与 `WEB_SEARCH_FIELDS` 的字段顺序一一对应。凭据明文只进草稿：非编辑态渲染成掩码，
/// 进输入态时回填到输入缓冲，用户清空后提交并保存即删掉磁盘上的这把凭据。
pub(super) fn web_search_form_values(row: &WebSearchRow) -> Vec<FieldValue> {
    vec![
        FieldValue::Text(row.engine.clone()),
        FieldValue::Text(row.tavily_api_key.clone()),
        FieldValue::Text(row.exa_api_key.clone()),
        FieldValue::Text(row.firecrawl_api_key.clone()),
        FieldValue::Text(row.anysearch_api_key.clone()),
        FieldValue::Text(row.tinyfish_api_key.clone()),
        FieldValue::Text(row.github_token.clone()),
        FieldValue::Text(row.deepseek_search_url.clone()),
        FieldValue::Text(row.deepseek_api_key.clone()),
        FieldValue::Text(row.grok_search_url.clone()),
        FieldValue::Text(row.grok_api_key.clone()),
        FieldValue::Text(row.grok_model.clone()),
        FieldValue::Text(row.keenable_api_key.clone()),
    ]
}

impl SettingsState {
    /// 联网搜索页的保存：草稿原样交给宿主。
    ///
    /// 宿主按草稿值写回：非空即改/填这把凭据，空串即删掉磁盘上的这把凭据
    /// （见 `App::apply_web_search_form`）。
    pub(super) fn save_web_search_form(&mut self) -> Option<SettingsEvent> {
        let form = self.form_mut()?;
        form.input_key(KeyCode::Enter);
        Some(SettingsEvent::Apply(SettingsChange::Form {
            kind: FormKind::WebSearch,
            values: form.values().to_vec(),
        }))
    }
}
