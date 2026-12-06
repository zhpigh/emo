# Validate the declared five-PR enrollment roster. Input: one roster object.
def utc: test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$")
    and (. as $s | try ((fromdateiso8601 | todateiso8601) == $s) catch false);
def valid_number: type == "number" and . > 0 and floor == .;
if .schema != "emo.dev-speed-pilot-roster/v1"
   or (.pilot | type != "object")
   or .pilot.target_size != 5
   or (.pilot.enrolled_record_fields != ["enrollment_order", "number", "enrolled_at", "scope_class"])
   or (.pilot.evaluation_status | IN("not_started", "in_progress", "complete") | not)
   or (.enrolled | type != "array")
   or (.enrolled | length) > 5
   or any(.enrolled[];
       type != "object"
       or (keys != ["enrolled_at", "enrollment_order", "number", "scope_class"])
       or (.enrollment_order | valid_number | not)
       or (.number | valid_number | not)
       or (.enrolled_at | utc | not)
       or (.scope_class | IN("docs", "code", "security_ci") | not))
   or ((.enrolled | map(.enrollment_order)) as $orders
       | $orders != [range(1; ($orders | length) + 1)])
   or ((.enrolled | map(.enrolled_at)) as $times | $times != ($times | sort))
   or ((.enrolled | map(.number)) as $numbers
       | ($numbers | length) != ($numbers | unique | length))
   or (if .pilot.evaluation_status == "not_started" then (.enrolled | length) != 0
       elif .pilot.evaluation_status == "in_progress" then (.enrolled | length) < 1
       else (.enrolled | length) != 5 end)
then error("Invalid pilot enrollment roster") else . end
