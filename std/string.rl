// Standard Library: String
//
// Pure-Restrict string helpers built on compiler-registered string primitives
// (`string_length`, `string_byte_at`, `string_slice`, `string_index_of`,
// `string_split`, `string_join`, `string_ends_with`, `char_from_code`).

pub fun string_is_empty: (s: String) -> Boolean = {
    (s |> string_length) == 0
}

pub fun string_non_empty: (s: String) -> Boolean = {
    (s |> string_length) > 0
}

pub fun string_repeat: (s: String, count: Int32) -> String = {
    ([0..count] map { s }, "") string_join
}

pub fun string_join_simple: (parts: List<String>, sep: String) -> String = {
    (parts, sep) string_join
}

pub fun string_lines: (s: String) -> List<String> = {
    s { |text|
        val len = text |> string_length
        len == 0 then {
            []
        } else {
            val trimmed_end = (text, "\n") string_ends_with then {
                (text, 0, len - 1) string_slice ?? text
            } else {
                text
            }
            val raw = (trimmed_end, "\n") string_split
            raw map { |current|
                val l = current |> string_length
                (current, "\r") string_ends_with then {
                    (current, 0, l - 1) string_slice ?? current
                } else {
                    current
                }
            }
        }
    }
}

pub fun string_words: (s: String) -> List<String> = {
    ((((s, "\t", " ") string_replace, "\n", " ") string_replace, "\r", " ") string_replace, " ") string_split filter {
        it.length > 0
    }
}

pub fun string_replace: (s: String, target: String, replacement: String) -> String = {
    (target.length == 0) then {
        s
    } else {
        ((s, target) string_split, replacement) string_join
    }
}

pub fun string_pad_left: (s: String, width: Int32, pad: String) -> String = {
    val len = s.length
    val pad_len = pad.length
    (len >= width) || (pad_len <= 0) then {
        s
    } else {
        val needed = width - len
        val reps = (needed + pad_len - 1) / pad_len
        val prefix = ((pad, reps) string_repeat) { |full_pad|
            (full_pad, 0, needed) string_slice ?? full_pad
        }
        prefix + s
    }
}

pub fun string_pad_right: (s: String, width: Int32, pad: String) -> String = {
    val len = s.length
    val pad_len = pad.length
    (len >= width) || (pad_len <= 0) then {
        s
    } else {
        val needed = width - len
        val reps = (needed + pad_len - 1) / pad_len
        val suffix = ((pad, reps) string_repeat) { |full_pad|
            (full_pad, 0, needed) string_slice ?? full_pad
        }
        s + suffix
    }
}

pub fun string_to_upper_ascii: (s: String) -> String = {
    s { |text|
        val len = text |> string_length
        mut val parts: List<String> = []
        mut val chunk_start = 0
        mut val i = 0
        i < len while {
            val b = (text, i) string_byte_at ?? -1
            ((b >= 97) && (b <= 122)) then {
                i > chunk_start then {
                    val chunk = (text, chunk_start, i) string_slice ?? ""
                    parts = (parts, chunk) list_append
                }
                val ch = ((b - 32) |> char_from_code) match {
                    Some (c) => { c |> display }
                    None => { "" }
                }
                parts = (parts, ch) list_append
                chunk_start = i + 1
            }
            i = i + 1
        }
        chunk_start < len then {
            val tail_chunk = (text, chunk_start, len) string_slice ?? ""
            parts = (parts, tail_chunk) list_append
        }
        (parts, "") string_join
    }
}

pub fun string_to_lower_ascii: (s: String) -> String = {
    s { |text|
        val len = text |> string_length
        mut val parts: List<String> = []
        mut val chunk_start = 0
        mut val i = 0
        i < len while {
            val b = (text, i) string_byte_at ?? -1
            ((b >= 65) && (b <= 90)) then {
                i > chunk_start then {
                    val chunk = (text, chunk_start, i) string_slice ?? ""
                    parts = (parts, chunk) list_append
                }
                val ch = ((b + 32) |> char_from_code) match {
                    Some (c) => { c |> display }
                    None => { "" }
                }
                parts = (parts, ch) list_append
                chunk_start = i + 1
            }
            i = i + 1
        }
        chunk_start < len then {
            val tail_chunk = (text, chunk_start, len) string_slice ?? ""
            parts = (parts, tail_chunk) list_append
        }
        (parts, "") string_join
    }
}
