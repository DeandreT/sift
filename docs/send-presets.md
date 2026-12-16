# Send presets

A preset is a local JSON file for one named queue or topic on one saved
profile. It can fill metadata without rewriting your payload. It's not a
message template: a template stores one message, including its body.

1. Copy [the example](examples/dispatch.sift-preset.json) outside the repository.
   Set `profile_id` to a saved profile UUID from `sift-cli profile list`, set
   `environment` to its explicit `dev`, `staging` or `prod` label, and choose
   `destination` (`{"queue":"events"}` or `{"topic":"events"}`). Keep files
   private. Don't put credentials in them.
2. In **Send**, select **Open payload** or **Open template**, then **Apply preset**.
   Try a file named `sample.json` containing
   `{"header":{"unit":"orchard","class":"rush"}}`. The alias can change the
   destination within the current connection's scope, never the profile.
   Use an empty `fields` array for a destination shortcut alone.
3. If you load a payload after applying the preset, review opens automatically.
   **Review resolved values** shows the actual profile, target, values, sources
   and omissions. Go back to change inputs or open another payload. Each new
   review generates fresh IDs. Repainting or confirming does not. Type the
   destination name and select **Send reviewed message** to submit one copy.
   Use an absolute enqueue time for scheduling. **Remove preset** restores the
   original route and ordinary composer.
4. **Remember preset** saves an opt-in local snapshot, including literal defaults,
   beside the app configuration. It saves neither draft content nor source paths.
   Use **Saved presets** to reopen by profile, alias and destination or **Forget**
   to remove the snapshot. Changes to the source file don't update the snapshot:
   forget the old alias, open the revised file and remember it again. Saved changes
   require reselection before review. Each profile can store 16 presets (256 KiB).

## Field rules (v1)

- Use `app.<name>` for an application property. Broker keys are `message_id`,
  `correlation_id`, `subject`, `content_type`, `session_id`, `partition_key`,
  `reply_to_session_id`, `reply_to` and `to`. `to` is metadata, not a route.
- `source` is `uuid` (v4), `ulid`, `timestamp` (UTC RFC 3339), `filename`
  (basename only), `extension` (last suffix without dot), `payload_type`
  (draft content type or `application/octet-stream`), `manual` (draft),
  `{"literal":"text"}` or `{"pointer":"/header/unit"}`. All references to
  the same generator share one value per resolution. Pointers read scalar
  values from the original JSON, not an inflated or formatted preview.
- `classify` maps exact JSON scalar text to a label. The example maps `rush`
  and `standard` to different document kinds. `otherwise` covers an unmatched
  scalar. Missing or null inputs stay missing. Use up to 64 distinct cases.
- Replacing a payload refreshes the inferred media type. A manually edited
  type or a template value wins. Broker text is compared and sent exactly in
  preset mode: empty means absent, whitespace-only is invalid, and ` rush `
  conflicts with a protected `rush`.
- Application `kind`: `string` (default), `bool`, `int` (i32), `long` (i64),
  `uuid`. Broker values are strings. Values are required and protected by
  default. `optional: true` omits absent/null inputs. Blank or invalid values
  still fail. `allow_override: true` accepts a matching typed draft value.
  For the example, add custom property `priority` with type **Int**.
- `when` compares a pointer's scalar text exactly to `equals`. A missing or
  different value omits the field and rejects a conflicting draft value.
  Other draft properties are preserved. Duplicate or case-conflicting names
  are rejected. Limits: 64 KiB preset, 64 fields, 32 KiB per resolved field,
  4 MiB payload or template input, 128 application properties and 64 KiB of
  metadata (including the draft). Review shows eight fields per page.
  No scripts, interpolation or file references.

## Offline preview

```sh
sift-cli message preset --profile staging --preset dispatch.sift-preset.json --file sample.json --include-message
```

This reads local saved profile metadata and up to 4 MiB of payload. It does
not connect, check live permissions or send. Omit `--include-message` to keep
values and the full resolved template out of output. Treat detailed output as
sensitive. `--file -` reads stdin without a filename. `--template` treats the
file as a Sift template with draft properties (no payload filename). An offline
preview and a new desktop review are independent.
