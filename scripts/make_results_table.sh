#!/usr/bin/env bash
MIN_HYPERFINE_VERSION="2.0.0"

version_ge() {
    [ "$1" = "$2" ] && return 0
    [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n1)" = "$2" ]
}

check_hyperfine_version() {
    if ! command -v hyperfine >/dev/null 2>&1; then
        echo "Error: hyperfine is not installed. This script requires hyperfine >= ${MIN_HYPERFINE_VERSION}." >&2
        echo "       Install it from https://github.com/sharkdp/hyperfine#installation" >&2
        exit 1
    fi

    local installed_version
    installed_version=$(hyperfine --version | awk '{print $2}')

    if ! version_ge "$installed_version" "$MIN_HYPERFINE_VERSION"; then
        echo "Error: found hyperfine ${installed_version}, but this script requires hyperfine >= ${MIN_HYPERFINE_VERSION}." >&2
        echo "       was introduced in hyperfine 2.0.0 and is incompatible with older 1.x exports." >&2
        echo "       Please upgrade hyperfine: https://github.com/sharkdp/hyperfine#installation" >&2
        exit 1
    fi
}

check_hyperfine_version

cd "$(dirname "$0" )" || exit
cd ..
printf "Benchmark results for %s\n\n" "$(uname -a)"

mapfile -d '' files < <(find bench_results -type f -name '*.md' -print0 | sort -z)

awk '
function trim(s) {
    gsub(/^[ \t]+|[ \t]+$/, "", s)
    return s
}
function add_row(group, test, fdf, fd, speedup, relative,    row, col, text, size) {
    row = ++rows[group]
    cells[group, row, 1] = test
    cells[group, row, 2] = fdf
    cells[group, row, 3] = fd
    cells[group, row, 4] = speedup
    cells[group, row, 5] = relative
    for (col = 1; col <= 5; col++) {
        text = cells[group, row, col]
        # Count the plus-minus sign as one column even on byte-oriented awk.
        gsub(/±/, "x", text)
        size = length(text)
        sizes[group, row, col] = size
        if (size > widths[group, col]) widths[group, col] = size
    }
}
function print_table(group,    row, col) {
    for (row = 1; row <= rows[group]; row++) {
        printf "|"
        for (col = 1; col <= 5; col++) {
            printf " %s%*s |", cells[group, row, col], widths[group, col] - sizes[group, row, col], ""
        }
        print ""
    }
}
function case_label_from_filename(path,    parts, filename, label, count) {
    count = split(path, parts, "/")
    filename = parts[count]
    gsub(/\.md$/, "", filename)
    gsub(/^results-/, "", filename)
    if (filename ~ /cold-cache/) {
        label = "cold-cache"
    } else if (filename ~ /warm-cache/) {
        label = "warm-cache"
    } else {
        label = filename
    }
    return label
}
BEGIN {
    add_row("cold-cache", "Test Case", "fdf Mean", "fd Mean", "Speedup", "Relative")
    add_row("cold-cache", ":----------", ":--------:", ":-------:", ":-------:", ":--------:")
    add_row("warm-cache", "Test Case", "fdf Mean", "fd Mean", "Speedup", "Relative")
    add_row("warm-cache", ":----------", ":--------:", ":-------:", ":-------:", ":--------:")
    speedup_sum = 0
    speedup_count = 0
    group_speedup_sum["cold-cache"] = 0
    group_speedup_count["cold-cache"] = 0
    group_speedup_sum["warm-cache"] = 0
    group_speedup_count["warm-cache"] = 0
    seq = 0
}

function mean_value(s,    parts) {
    split(s, parts, " ± ")
    return parts[1] + 0
}
{
    if ($0 !~ /^\|/) {
        next
    }
    if ($0 ~ /\|:/) {
        next
    }
    if ($0 ~ /Command.*Mean.*Change.*Factor/) {
        next
    }

    # hyperfine >= 2.0.0 markdown rows look like:
    # | `command` | mean ± stddev | change | factor |
    # Splitting on a bare "|" (rather than " | ") keeps empty cells (e.g. the
    # Change/Factor columns on the reference row) from swallowing neighbouring fields.
    # Benchmarked commands can themselves contain a literal escaped pipe (e.g. a regex
    # pattern with "\|"), so mask those before splitting and restore them afterwards.
    line = $0
    gsub(/\\\|/, "\001", line)
    n = split(line, fields, "|")
    for (i = 1; i <= n; i++) {
        gsub(/\001/, "\\|", fields[i])
    }
    if (n < 5) {
        next
    }

    command = trim(fields[2])
    mean = trim(fields[3])
    change = trim(fields[4])
    factor = trim(fields[5])
    relative = change
    if (factor != "") {
        relative = relative " " factor
    }
    is_cold_cache_file = (FILENAME ~ /cold-cache/)
    case_label = case_label_from_filename(FILENAME)

    if (command ~ /^`fdf /) {
        key = command
        gsub(/^`fdf /, "", key)
        gsub(/`$/, "", key)
        composite_key = case_label SUBSEP key
        fdf_mean[composite_key] = mean
        if (is_cold_cache_file) {
            cold_cache_key[composite_key] = 1
        }
        if (!(composite_key in order)) {
            order[composite_key] = ++seq
            keys[seq] = composite_key
            commands[composite_key] = key
        }
    } else if (command ~ /^`fd /) {
        key = command
        gsub(/^`fd /, "", key)
        gsub(/`$/, "", key)
        composite_key = case_label SUBSEP key
        fd_mean[composite_key] = mean
        fd_relative[composite_key] = relative
        if (is_cold_cache_file) {
            cold_cache_key[composite_key] = 1
        }
        if (!(composite_key in order)) {
            order[composite_key] = ++seq
            keys[seq] = composite_key
            commands[composite_key] = key
        }
    }
}
END {
    for (i = 1; i <= seq; i++) {
        composite_key = keys[i]
        if ((composite_key in fdf_mean) && (composite_key in fd_mean)) {
            fdf_val = mean_value(fdf_mean[composite_key])
            fd_val = mean_value(fd_mean[composite_key])
            group = (composite_key in cold_cache_key) ? "cold-cache" : "warm-cache"
            display_key = "`" commands[composite_key] "`"
            if (fdf_val > 0) {
                speedup_value = fd_val / fdf_val
                if (speedup_value >= 1) {
                    speedup = sprintf("%.2fx", speedup_value)
                } else {
                    speedup = sprintf("%.2fx slower", 1 / speedup_value)
                }
                speedup_sum += speedup_value
                speedup_count++
                group_speedup_sum[group] += speedup_value
                group_speedup_count[group]++
            } else {
                speedup = "N/A"
            }
            add_row(group, display_key, fdf_mean[composite_key], fd_mean[composite_key], speedup, fd_relative[composite_key])
        }
    }

    print "## Cold cache\n"
    print_table("cold-cache")
    if (group_speedup_count["cold-cache"] > 0) {
        printf "\nCold cache average speedup: **%.2fx**\n", group_speedup_sum["cold-cache"] / group_speedup_count["cold-cache"]
    }

    print "\n## Warm cache\n"
    print_table("warm-cache")
    if (group_speedup_count["warm-cache"] > 0) {
        printf "\nWarm cache average speedup: **%.2fx**\n", group_speedup_sum["warm-cache"] / group_speedup_count["warm-cache"]
    }

    if (speedup_count > 0) {
        avg_speedup = sprintf("%.2fx", speedup_sum / speedup_count)
        printf "\nOverall average speedup: **%s**\n", avg_speedup
    }
}
' "${files[@]}" > results_table.md

cat results_table.md
