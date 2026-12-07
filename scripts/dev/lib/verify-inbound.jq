# Never print the text. Only synthetic replies need a reference as output.
# No trimming, substring match, or unbounded mention removal. Accept at most
# one platform-rendered mention with a corroborating single mention in metadata.
def exact_marker:
  .text == $marker or (
    .envelope.mentions as $m |
    ($m | type == "array" and length == 1) and ($m[0] | type == "string" and length > 0) and (
      ($source == "feishu" and .text == ("@_user_1 " + $marker)) or
      ($source == "slack" and ($m[0] | test("^[A-Z0-9]+$")) and .text == ("<@" + $m[0] + "> " + $marker)) or
      ($source == "discord" and ($m[0] | test("^[0-9]+$")) and .text == ("<@" + $m[0] + "> " + $marker))
    )
  );
select(.ok == true and .data.kind == "messages") |
first(.data.messages[] | select(
  .envelope.source == $source and .envelope.conversation_id == $target and
  .envelope.sender_hash == $sender and .envelope.kind == "text" and
  (.envelope.message_id | type == "string" and length > 0) and exact_marker
) | if $mode == "live" then "observed" else .envelope.message_id end)
