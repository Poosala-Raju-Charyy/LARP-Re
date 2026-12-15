#!/usr/bin/env bash
set -euo pipefail

run_ci=true
code_changed=true

if [[ "${EVENT_NAME:-}" == "pull_request" ]]; then
  if [[ -z "${BASE_SHA:-}" || -z "${HEAD_SHA:-}" ]] ||
    ! git cat-file -e "${BASE_SHA}^{commit}" 2>/dev/null ||
    ! git cat-file -e "${HEAD_SHA}^{commit}" 2>/dev/null; then
    echo "::warning::Could not verify the pull request base and head; running full CI."
  else
    merge_base="$(git merge-base "$BASE_SHA" "$HEAD_SHA" 2>/dev/null || true)"
    if [[ -z "$merge_base" ]] || ! git cat-file -e "${merge_base}^{commit}" 2>/dev/null; then
      echo "::warning::Could not find the pull request merge base; running full CI."
    else
      temp_dir="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
      changed_files_file="$(mktemp "${temp_dir%/}/larp-ci-files.XXXXXX")"
      trap 'rm -f "$changed_files_file"' EXIT

      if git diff --no-renames --name-only -z "$merge_base" "$HEAD_SHA" > "$changed_files_file"; then
        mapfile -d '' -t changed_files < "$changed_files_file"
        if ((${#changed_files[@]} > 0)); then
          run_ci=false
          code_changed=false
          for file in "${changed_files[@]}"; do
            path="${file,,}"
            case "$path" in
              # These Markdown files are consumed by Rust build/tests, not just documentation.
              docs/troubleshooting-and-crashes.md|docs/environment-variables.md)
                run_ci=true
                code_changed=true
                ;;
              *.md)
                ;;
              *)
                run_ci=true
                ;;
            esac

            case "$path" in
              docs/*.md|locales/*|.github/issue_template/*|readme.md|contributing.md|license*)
                ;;
              *)
                code_changed=true
                ;;
            esac

            if [[ "$run_ci" == "true" && "$code_changed" == "true" ]]; then
              break
            fi
          done
        else
          echo "::warning::The pull request diff contains no paths; running full CI."
        fi
      else
        echo "::warning::Could not classify the pull request diff; running full CI."
      fi
    fi
  fi
fi

echo "run_ci=$run_ci" >> "$GITHUB_OUTPUT"
echo "code_changed=$code_changed" >> "$GITHUB_OUTPUT"
if [[ "$run_ci" == "false" ]]; then
  echo "Markdown-only pull request; skipping heavyweight CI jobs (Hygiene still runs)."
elif [[ "$code_changed" == "false" ]]; then
  echo "Docs/locales-only change; skipping Windows and Wine Rust builds."
fi
