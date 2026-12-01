# Synthetic offline import fixtures

These fixtures model only Slack's standard synthetic shapes used by the
offline adapter tests:

- a daily history/import message array;
- a nested `message_changed` envelope;
- a `message_deleted` envelope;
- a bot message without `user`; and
- attachment metadata whose URL is never fetched.

They contain no real export, token, company identifier, or usable endpoint.
The parser receives workspace/team/channel IDs through an explicit mapping and
does not infer them from filenames or channel names.
