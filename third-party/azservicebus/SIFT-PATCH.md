# Sift's azservicebus dependency

This is the library source from [azservicebus 0.25.1](https://crates.io/crates/azservicebus/0.25.1)
by Minghua Wu, upstream revision `14f8db87131da8748b6a8df2a4aa42505d167dd5`.
The upstream crate declares `MIT` in its manifest. Only library code and
package metadata are included.

The patch exposes nullable session state and one-shot set/clear on the
held receiver. Azure's SDK sends AMQP `null` to
clear state and a binary value (including zero bytes) to set it. Upstream's
Rust API can only send and decode binary. Sift uses one attempt for a write
so an unconfirmed reply cannot trigger a second submission. State replies
are matched by correlation ID on a separate management link in the same
AMQP session, scoped to the held receiver by its associated link name.
Remove this patch when the dependency exposes equivalent behavior.

The SAS parser also accepts a signed resource (`sr`) in any parameter
position, including tokens emitted by the upstream signer's own format.

For archives only, `ServiceBusReceiver::peek_evidence` makes one explicit
Peek on a dedicated zero-prefetch receiver. The response decoder retains
the original entry count so this method can reject a missing `message`
field instead of silently filtering it. It avoids updating the SDK cursor:
Sift checks the raw sequence annotation before using SDK accessors that
assume a signed long or supply zero when the annotation is absent. Ordinary
and session Peek keep their existing behavior. Retire the dedicated link
on interruption. Remove this addition when upstream exposes strict page
validation before cursor updates.
