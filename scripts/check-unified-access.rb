#!/usr/bin/env ruby
# frozen_string_literal: true

# Offline consistency check for the standard emo MCP/CLI/Skill entry points.
# Uses only the Ruby standard library; no network, credentials, or daemon needed.
require 'json'
require 'pathname'

ROOT = Pathname.new(__dir__).join('..').expand_path
DOC = ROOT.join('docs/unified-access.md')
MANIFEST = ROOT.join('docs/assets/emo-unified-access.json')
SCHEMA = ROOT.join('docs/assets/emo-unified-access.schema.json')
PLUGIN_GUIDE = ROOT.join('plugins/generic/GUIDE.md')
CLAUDE_SKILL = ROOT.join('plugins/claude-code/skills/emo/SKILL.md')
CODEX_SKILL = ROOT.join('plugins/codex/AGENTS.md')
SETUP_SOURCE = ROOT.join('crates/emo-cli/src/setup.rs')
CLI_SOURCE = ROOT.join('crates/emo-cli/src/main.rs')
MCP_SOURCE = ROOT.join('crates/emo-mcp/src/lib.rs')

FAILURES = []

def check(label)
  result = yield
  FAILURES << "#{label}: #{result}" if result.is_a?(String)
  puts "ok - #{label}"
end

def read(path)
  check("#{path.relative_path_from(ROOT)} exists") do
    return "missing" unless path.file?
  end
  path.read(encoding: 'UTF-8')
end

# A minimal JSON Schema draft-07 validator for the keywords used by the
# bundled schema: type, const, required, additionalProperties, properties,
# pattern, minItems/maxItems, minLength, and items.
def valid_against_schema?(value, schema, path = '$')
  return "expected #{schema['type']} at #{path}, got #{value.class}" if schema['type'] &&
    !case schema['type']
      when 'object' then value.is_a?(Hash)
      when 'array' then value.is_a?(Array)
      when 'string' then value.is_a?(String)
      when 'boolean' then value == true || value == false
      else false
      end

  if schema.key?('const') && value != schema['const']
    return "expected #{schema['const'].inspect} at #{path}, got #{value.inspect}"
  end
  if schema['pattern'] && value.is_a?(String) && !value.match?(Regexp.new(schema['pattern']))
    return "#{value.inspect} does not match #{schema['pattern']} at #{path}"
  end
  if schema['minLength'] && value.is_a?(String) && value.length < schema['minLength']
    return "#{path} is shorter than #{schema['minLength']}"
  end

  if value.is_a?(Hash)
    schema.fetch('required', []).each do |key|
      return "missing required key #{key} at #{path}" unless value.key?(key)
    end
    properties = schema.fetch('properties', {})
    if schema['additionalProperties'] == false
      extras = value.keys - properties.keys
      return "unexpected keys at #{path}: #{extras.join(', ')}" unless extras.empty?
    end
    properties.each do |key, subschema|
      next unless value.key?(key)

      error = valid_against_schema?(value[key], subschema, "#{path}.#{key}")
      return error if error
    end
  end

  if value.is_a?(Array)
    if schema['minItems'] && value.length < schema['minItems']
      return "#{path} has fewer than #{schema['minItems']} items"
    end
    if schema['maxItems'] && value.length > schema['maxItems']
      return "#{path} has more than #{schema['maxItems']} items"
    end
    if schema['items']
      value.each_with_index do |item, index|
        error = valid_against_schema?(item, schema['items'], "#{path}[#{index}]")
        return error if error
      end
    end
  end

  nil
end

doc_text = read(DOC)
manifest_text = read(MANIFEST)
schema_text = read(SCHEMA)
guide_text = read(PLUGIN_GUIDE)
skill_text = read(CLAUDE_SKILL)
codex_text = read(CODEX_SKILL)
setup_text = read(SETUP_SOURCE)
cli_text = read(CLI_SOURCE)
mcp_text = read(MCP_SOURCE)

check('authoritative document declares all four layers') do
  missing = ['MCP stdio', 'CLI', 'Skill file', 'Safe custom scripts'].reject { |layer| doc_text.include?(layer) }
  "missing layers: #{missing.join(', ')}" unless missing.empty?
end

check('authoritative document declares capability boundary') do
  names = %w[list_channels list_conversations read_messages send_message doctor setup send recv]
  missing = names.reject { |name| doc_text.include?(name) }
  "missing capabilities: #{missing.join(', ')}" unless missing.empty?
end

check('authoritative document declares invariants') do
  required = ['One resident `emo-daemon`', 'Unix socket', 'emo 客户端不持久化消息',
              'Explicit send authorization', 'EMO_SEND_ROOT', 'Official interfaces only',
              'environment variables', 'never steals focus']
  missing = required.reject { |item| doc_text.include?(item) }
  "missing invariants: #{missing.join(', ')}" unless missing.empty?
end

manifest = nil
schema = nil
check('manifest and schema are valid JSON') do
  begin
    manifest = JSON.parse(manifest_text)
    schema = JSON.parse(schema_text)
  rescue JSON::ParserError => e
    "JSON parse error: #{e.message}"
  end
end

if manifest && schema
  check('manifest conforms to its bundled schema') { valid_against_schema?(manifest, schema) }
  check('manifest points to the authoritative document') do
    "wrong authority: #{manifest['authority']}" unless manifest['authority'] == DOC.relative_path_from(ROOT).to_s
  end
  check('manifest carries config names only, not secret values') do
    bad = manifest['environment']['names_only'].reject { |name| name.match?(/\AEMO_[A-Z0-9_]+\z/) }
    "invalid env names: #{bad.join(', ')}" unless bad.empty?
  end
end

check('all handwritten and generated skills converge on the authority') do
  sources = {
    PLUGIN_GUIDE => guide_text,
    CLAUDE_SKILL => skill_text,
    CODEX_SKILL => codex_text,
    SETUP_SOURCE => setup_text
  }
  missing = sources.select { |_path, text| !text.include?('docs/unified-access.md') }
  "no authority link in: #{missing.keys.map { |p| p.relative_path_from(ROOT) }.join(', ')}" unless missing.empty?
end

check('examples contain no real paths or credentials') do
  sources = { 'manifest' => manifest_text, 'guide' => guide_text, 'skill' => skill_text, 'doc' => doc_text }
  patterns = {
    'absolute home path' => %r{(?<!<)/Users/[A-Za-z0-9._-]+},
    'absolute project path' => %r{(?<!<)/home/[A-Za-z0-9._-]+},
    'secret assignment' => /(?:APP_SECRET|CLIENT_SECRET|BOT_SECRET|APP_ID|CLIENT_ID|BOT_ID|TOKEN)\s*[:=]\s*['"][A-Za-z0-9_\-]{16,}['"]/
  }
  problems = sources.flat_map do |name, text|
    patterns.each_with_object([]) do |(label, pattern), found|
      found << "#{name}: #{label}" if pattern.match?(text)
    end
  end
  "found: #{problems.join(', ')}" unless problems.empty?
end

check('documented tool names match implementation') do
  mcp_names = MCP_SOURCE.read(encoding: 'UTF-8').scan(/"name":\s*"([a-z_]+)"/).flatten.uniq
  cli_names = CLI_SOURCE.read(encoding: 'UTF-8').scan(/^\s{4}(Setup|Send|Recv|Doctor)\b/).flatten.map(&:downcase).uniq
  expected_mcp = %w[list_channels list_conversations read_messages send_message desktop_status list_desktop_conversations read_desktop_conversation]
  expected_cli = %w[setup send recv doctor]
  problems = []
  problems << "MCP definitions differ: #{(expected_mcp - mcp_names).inspect}" unless (expected_mcp - mcp_names).empty?
  problems << "CLI variants differ: #{(expected_cli - cli_names).inspect}" unless (expected_cli - cli_names).empty?
  [manifest && manifest.dig('capabilities', 'mcp_tools'), manifest && manifest.dig('capabilities', 'cli_commands')].compact.each do |listed|
    problems << "manifest lists unknown name: #{listed.find { |name| !mcp_names.include?(name) && !cli_names.include?(name) }}" if listed.any? { |name| !mcp_names.include?(name) && !cli_names.include?(name) }
  end
  problems.join('; ') unless problems.empty?
end

check('no claim of real-account or handshake success') do
  pattern = /(?:real[- ]account (?:delivery|login|test) (?:is |was )?(?:successful|succeeded|passed|verified)|MCP handshake (?:success|succeeded)|verified against (?!a ))/i
  claims = [doc_text, guide_text, skill_text].select { |text| text.match?(pattern) }
  "success claim found in #{claims.length} source(s)" unless claims.empty?
end

if FAILURES.empty?
puts "unified-access consistency: PASS"
else
  warn "unified-access consistency: FAIL"
  FAILURES.each { |failure| warn "- #{failure}" }
  exit 1
end
