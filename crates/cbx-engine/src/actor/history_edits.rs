//! History edits and grouping share the writer's admission budget.
use super::{
    ClipItemId, ClipboardXError, CoreEngineActor, GroupId, WRITE_ENVELOPE_BYTES, string_list_bytes,
    vector_bytes,
};

impl CoreEngineActor {
    pub fn update_alias(
        &self,
        id: ClipItemId,
        alias: impl Into<String>,
    ) -> Result<(), ClipboardXError> {
        let alias = alias.into();
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(alias.capacity());
        self.exec_sized(bytes, move |e| e.update_alias(id, &alias))
    }

    pub fn update_ocr_text(
        &self,
        id: ClipItemId,
        ocr_text: impl Into<String>,
    ) -> Result<(), ClipboardXError> {
        let ocr_text = ocr_text.into();
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(ocr_text.capacity());
        self.exec_sized(bytes, move |e| e.update_ocr_text(id, &ocr_text))
    }

    pub fn create_text_item(
        &self,
        text: impl Into<String>,
        alias: impl Into<String>,
        group_id: Option<GroupId>,
    ) -> Result<ClipItemId, ClipboardXError> {
        let text = text.into();
        let alias = alias.into();
        let bytes =
            WRITE_ENVELOPE_BYTES.saturating_add(text.capacity().saturating_add(alias.capacity()));
        self.exec_sized(bytes, move |e| e.create_text_item(&text, &alias, group_id))
    }

    pub fn update_item_text(
        &self,
        id: ClipItemId,
        new_text: impl Into<String>,
    ) -> Result<ClipItemId, ClipboardXError> {
        let new_text = new_text.into();
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(new_text.capacity());
        self.exec_sized(bytes, move |e| e.update_item_text(id, &new_text))
    }

    pub fn create_group(&self, name: impl Into<String>) -> Result<GroupId, ClipboardXError> {
        let name = name.into();
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(name.capacity());
        self.exec_sized(bytes, move |e| e.create_group(&name))
    }

    pub fn rename_group(
        &self,
        id: GroupId,
        new_name: impl Into<String>,
    ) -> Result<String, ClipboardXError> {
        let new_name = new_name.into();
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(new_name.capacity());
        self.exec_sized(bytes, move |e| e.rename_group(id, &new_name))
    }

    pub fn delete_group(&self, id: GroupId) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.delete_group(id))
    }

    pub fn assign_group(
        &self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.assign_group(item_id, group_id))
    }

    pub fn assign_group_batch(
        &self,
        ids: Vec<ClipItemId>,
        group_id: Option<GroupId>,
    ) -> Result<usize, ClipboardXError> {
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(vector_bytes::<ClipItemId>(ids.capacity()));
        self.exec_sized(bytes, move |e| e.assign_group_batch(&ids, group_id))
    }

    pub fn add_item_tags(
        &self,
        id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(string_list_bytes(tags.capacity(), &tags));
        self.exec_sized(bytes, move |e| e.add_item_tags(id, tags))
    }

    pub fn add_item_tag(
        &self,
        id: ClipItemId,
        tag: impl Into<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let tag = tag.into();
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(tag.capacity());
        self.exec_sized(bytes, move |e| e.add_item_tag(id, &tag))
    }

    pub fn remove_item_tag(
        &self,
        id: ClipItemId,
        tag: impl Into<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let tag = tag.into();
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(tag.capacity());
        self.exec_sized(bytes, move |e| e.remove_item_tag(id, &tag))
    }

    pub fn set_item_tags(
        &self,
        id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let bytes = WRITE_ENVELOPE_BYTES.saturating_add(string_list_bytes(tags.capacity(), &tags));
        self.exec_sized(bytes, move |e| e.set_item_tags(id, tags))
    }

    pub fn set_derived_text(
        &self,
        id: ClipItemId,
        derived_text: Option<String>,
    ) -> Result<(), ClipboardXError> {
        let bytes =
            WRITE_ENVELOPE_BYTES.saturating_add(derived_text.as_ref().map_or(0, String::capacity));
        self.exec_sized(bytes, move |e| {
            e.set_derived_text(id, derived_text.as_deref())
        })
    }
}
