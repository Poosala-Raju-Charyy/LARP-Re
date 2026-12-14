#!/usr/bin/env bash
set -euo pipefail

run_ci=true

if [[ "${EVENT_NAME:-}" == "pull_request" ]]; then
  if [[ -z "${BASE_SHA:-}" || -z "${HEAD_SHA:-}" ]] ||
    ! git cat-file -e "${BASE_SHA}^{commit}" 2>/dev/null ||
    ! git cat-file -e "${HEAD_SHA}^{commit}" 2>/dev/null; then
    echo "::warning::Could not verify the pull request base and head; running full CI."
  else
    temp_dir="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
    changed_files_file="$(mktemp "${temp_dir%/}/larp-ci-files.XXXXXX")"
    trap 'rm -f "$changed_files_file"' EXIT

    if git diff --no-renames --name-only -z "$BASE_SHA" "$HEAD_SHA" > "$changed_files_file"; then
      mapfile -d '' -t changed_files < "$changed_files_file"
      if ((${#changed_files[@]} > 0)); then
        run_ci=false
        for file in "${changed_files[@]}"; do
          if [[ "${file,,}" != *.md ]]; then
            run_ci=true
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

echo "run_ci=$run_ci" >> "$GITHUB_OUTPUT"
if [[ "$run_ci" == "false" ]]; then
  echo "Markdown-only pull request; skipping CI checks and builds."
fi
