# Secret Service 5.1.0

This source is from the published `secret-service` 5.1.0 crate (MIT or
Apache-2.0; see the accompanying licenses). Sift adds opt-in blocking
`create_item_no_prompt` and `delete_no_prompt` methods for the headless CLI.
They reuse the upstream session and Secret Service `CreateItem`/`Delete`
calls, returning a refusal if either operation asks for a prompt. They do
not call `Unlock` or the prompt interface. Existing interactive methods
retain their behavior. Drop this patch once upstream exposes equivalent APIs.
