#!/usr/bin/env ruby
# frozen_string_literal: true

require "yaml"

module WorkflowPinAudit
  FULL_SHA = /\A[0-9a-f]{40}\z/
  WORKFLOWS = File.expand_path("../workflows", __dir__)

  module_function

  def location(path, node)
    line = node.respond_to?(:start_line) ? node.start_line.to_i + 1 : 1
    "#{path}:#{line}"
  end

  def mapping_pairs(node)
    node.children.each_slice(2).to_a
  end

  def scalar_key?(node, value)
    node.is_a?(Psych::Nodes::Scalar) && node.value == value
  end

  def parse(text, path)
    stream = Psych.parse_stream(text, filename: path)
    unless stream.children.length == 1
      return [nil, ["#{path}: expected exactly one YAML document"]]
    end

    root = stream.children.first.root
    return [nil, ["#{path}: empty YAML document"]] unless root

    [root, []]
  rescue Psych::SyntaxError => error
    [nil, ["#{path}: YAML syntax error: #{error.problem}"]]
  end

  def node_property_problems(node, path)
    return [] unless node.respond_to?(:anchor) && (node.anchor || node.tag)

    ["#{location(path, node)}: YAML anchors and explicit tags are not supported by the security check"]
  end

  def uses_problems(value, path, key)
    at = location(path, key)
    unless value.is_a?(Psych::Nodes::Scalar)
      return ["#{at}: uses value is not a plain scalar"]
    end

    property_errors = node_property_problems(value, path)
    return property_errors unless property_errors.empty?

    ref = value.value.to_s
    if ref.empty? || ref.match?(/\s/) || ref.include?("$" + "{{") || ref.include?("}")
      return ["#{at}: uses value is not one verifiable token"]
    end

    return [] if ref.start_with?("./", "docker://")
    return [] if (match = /\A[^@\s]+@([0-9a-f]{40})\z/.match(ref)) && FULL_SHA.match?(match[1])

    ["#{at}: #{ref.inspect} is not pinned to a full 40-character commit SHA"]
  end

  def scan_nodes(node, path, problems)
    case node
    when Psych::Nodes::Alias
      problems << "#{location(path, node)}: YAML aliases are not supported by the security check"
    when Psych::Nodes::Mapping
      problems.concat(node_property_problems(node, path))
      mapping_pairs(node).each do |key, value|
        unless key.is_a?(Psych::Nodes::Scalar)
          problems << "#{location(path, key)}: non-scalar mapping key is not supported"
        else
          problems.concat(node_property_problems(key, path))
          if key.value == "<<" || key.tag == "tag:yaml.org,2002:merge"
            problems << "#{location(path, key)}: YAML merge keys are not supported"
          end
          problems.concat(uses_problems(value, path, key)) if key.value == "uses"
        end
        scan_nodes(key, path, problems)
        scan_nodes(value, path, problems)
      end
    when Psych::Nodes::Sequence
      problems.concat(node_property_problems(node, path))
      node.children.each { |child| scan_nodes(child, path, problems) }
    when Psych::Nodes::Scalar
      problems.concat(node_property_problems(node, path))
    end
  end

  def permission_value_problems(value, path, key, require_mapping: false)
    at = location(path, key)
    if value.is_a?(Psych::Nodes::Mapping)
      problems = node_property_problems(value, path)
      seen = {}
      mapping_pairs(value).each do |scope, access|
        unless scope.is_a?(Psych::Nodes::Scalar) && access.is_a?(Psych::Nodes::Scalar)
          problems << "#{location(path, scope)}: permission scope and access must be scalar"
          next
        end
        problems.concat(node_property_problems(scope, path))
        problems.concat(node_property_problems(access, path))
        name = scope.value.to_s
        if seen[name]
          problems << "#{location(path, scope)}: duplicate permission scope #{name.inspect}"
        end
        seen[name] = true
        unless %w[read none].include?(access.value.to_s)
          problems << "#{location(path, access)}: permission #{name.inspect} has unsafe or unknown access #{access.value.inspect}"
        end
      end
      return problems
    end

    if !require_mapping && value.is_a?(Psych::Nodes::Scalar) && value.value == "read-all"
      return node_property_problems(value, path)
    end

    ["#{at}: permissions must be a read-only mapping#{require_mapping ? ' (not a shorthand scalar)' : ' or read-all'}"]
  end

  def check_permissions(root, path, problems, require_ci: false)
    unless root.is_a?(Psych::Nodes::Mapping)
      problems << "#{path}: workflow root must be a mapping"
      return
    end

    root_pairs = mapping_pairs(root)
    top_level = root_pairs.select { |key, _| scalar_key?(key, "permissions") }
    if top_level.length > 1
      problems << "#{path}: duplicate top-level permissions keys"
    end
    if require_ci && top_level.length != 1
      problems << "#{path}: CI must declare exactly one top-level permissions mapping"
    end

    top_level.each do |key, value|
      problems.concat(permission_value_problems(value, path, key, require_mapping: require_ci))
    end

    if require_ci && top_level.length == 1
      value = top_level.first[1]
      unless value.is_a?(Psych::Nodes::Mapping)
        problems << "#{path}: CI top-level permissions must be a mapping"
      else
        contents = mapping_pairs(value).select { |scope, _| scalar_key?(scope, "contents") }
        unless contents.length == 1 && contents.first[1].is_a?(Psych::Nodes::Scalar) &&
               contents.first[1].value == "read"
          problems << "#{path}: CI top-level permissions must explicitly grant contents: read"
        end
      end
    end

    jobs = root_pairs.select { |key, _| scalar_key?(key, "jobs") }
    if jobs.length > 1
      problems << "#{path}: duplicate top-level jobs keys"
    end
    return if jobs.empty?

    jobs.each do |jobs_key, jobs_node|
      unless jobs_node.is_a?(Psych::Nodes::Mapping)
        problems << "#{location(path, jobs_key)}: jobs must be a mapping"
        next
      end

      mapping_pairs(jobs_node).each do |job_key, job_node|
        unless job_node.is_a?(Psych::Nodes::Mapping)
          problems << "#{location(path, job_key)}: job definition must be a mapping"
          next
        end

        job_permissions = mapping_pairs(job_node).select { |key, _| scalar_key?(key, "permissions") }
        if job_permissions.length > 1
          problems << "#{location(path, job_key)}: duplicate job-level permissions keys"
        end
        job_permissions.each do |key, value|
          problems.concat(permission_value_problems(value, path, key))
        end
      end
    end
  end

  def scan_text(text, path, require_ci: false, check_permission_scopes: false)
    root, problems = parse(text, path)
    return problems unless root

    scan_nodes(root, path, problems)
    if require_ci || check_permission_scopes
      check_permissions(root, path, problems, require_ci: require_ci)
    end
    problems.uniq
  end

  def assert(condition, message)
    raise message unless condition
  end

  def run_case(name)
    yield
    puts "PASS: #{name}"
  end
end

include WorkflowPinAudit

run_case("all current workflow action refs are immutable") do
  files = Dir.glob(File.join(WORKFLOWS, "*.{yml,yaml}")).sort
  assert(!files.empty?, "No workflow files found")
  errors = files.flat_map do |path|
    scan_text(File.read(path, encoding: "UTF-8"), path)
  end
  assert(errors.empty?, errors.join("\n"))
end

run_case("CI has an actual read-only top-level permissions mapping") do
  path = File.join(WORKFLOWS, "ci.yml")
  errors = scan_text(File.read(path, encoding: "UTF-8"), path, require_ci: true)
  assert(errors.empty?, errors.join("\n"))
end

run_case("sequence-item block scalar cannot hide a sibling uses key") do
  yaml = <<~YAML
    jobs:
      build:
        steps:
          - if: >-
              github.event_name == 'pull_request'
            uses: actions/checkout@v4
  YAML
  errors = scan_text(yaml, "fixture.yml")
  assert(errors.any? { |error| error.include?("uses") }, "Sibling uses key was not rejected")
end

run_case("escaped explicit uses and permissions keys are parsed") do
  action = "steps:\n  - ? \"us\\\n      es\"\n    : actions/checkout@v4\n"
  permission = "? \"per\\\n  missions\"\n: write-all\n"
  action_errors = scan_text(action, "action-fixture.yml")
  permission_errors = scan_text(permission, "permission-fixture.yml")
  assert(action_errors.any? { |error| error.include?("uses") }, "Escaped uses key was not rejected")
  assert(permission_errors.any? { |error| error.include?("permissions") }, "Escaped permissions key was not rejected")
end

run_case("flow mappings and duplicate keys cannot hide an unpinned action") do
  sha = "a" * 40
  flow = "steps: [{uses: actions/checkout@v4}]\n"
  duplicate = "steps:\n  - uses: actions/checkout@#{sha}\n    uses: actions/checkout@v4\n"
  assert(scan_text(flow, "flow.yml").any? { |error| error.include?("uses") }, "Flow mapping was not scanned")
  assert(scan_text(duplicate, "duplicate.yml").any? { |error| error.include?("uses") }, "Duplicate uses key was not scanned")
end

run_case("comments and block-scalar contents are not mistaken for YAML keys") do
  yaml = <<~YAML
    # comment: |
    jobs:
      build:
        steps:
          - run: |
              uses: actions/checkout@v4
          - uses: actions/checkout@#{'a' * 40}
  YAML
  errors = scan_text(yaml, "scalar-fixture.yml")
  assert(errors.empty?, errors.join("\n"))
end

run_case("local and Docker actions remain exempt while external refs require full SHAs") do
  yaml = <<~YAML
    steps:
      - uses: ./.github/actions/local
      - uses: docker://alpine:3.20
      - uses: actions/checkout@#{'b' * 40}
  YAML
  errors = scan_text(yaml, "valid-refs.yml")
  assert(errors.empty?, errors.join("\n"))
  unpinned = scan_text("steps:\n  - uses: actions/checkout@v4\n", "unpinned.yml")
  assert(unpinned.any? { |error| error.include?("uses") }, "Mutable tag was accepted")
end

run_case("anchors, aliases, and merge keys fail closed") do
  sha = "c" * 40
  anchored = "base: &base { uses: actions/checkout@#{sha} }\nsteps: [*base]\n"
  merged = "base: &base { permissions: { contents: write } }\njobs: { build: { <<: *base } }\n"
  assert(!scan_text(anchored, "anchor.yml").empty?, "Anchor/alias form was accepted")
  assert(!scan_text(merged, "merge.yml").empty?, "Merge-key form was accepted")
end

run_case("workflow and job permission grants reject writes and unknown values") do
  unsafe = [
    "permissions: write-all\n",
    "permissions: { contents: write }\n",
    "jobs: { build: { permissions: { issues: write } } }\n",
    "jobs: { build: { permissions: { contents: maybe } } }\n"
  ]
  unsafe.each_with_index do |yaml, index|
    assert(!scan_text(yaml, "unsafe-permissions-#{index}.yml", check_permission_scopes: true).empty?, "Unsafe permissions were accepted: #{yaml}")
  end
  safe = "permissions: { contents: read, issues: none }\njobs: { build: { permissions: { contents: read } } }\n"
  assert(scan_text(safe, "safe-permissions.yml", check_permission_scopes: true).empty?, "Read-only permissions were rejected")
end

run_case("missing or scalar CI permissions fail closed") do
  missing = scan_text("on: push\njobs: {}\n", "ci.yml", require_ci: true)
  scalar = scan_text("permissions: read-all\njobs: {}\n", "ci.yml", require_ci: true)
  assert(!missing.empty?, "Missing top-level permissions were accepted")
  assert(!scalar.empty?, "Scalar CI permissions were accepted")
end

run_case("invalid YAML fails closed") do
  errors = scan_text("jobs: [\n", "invalid.yml")
  assert(errors.any? { |error| error.include?("YAML syntax error") }, "Invalid YAML was accepted")
end
