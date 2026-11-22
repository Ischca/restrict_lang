// Standard Library: List
//
// Pure-Restrict list utilities complementing compiler-registered builtins
// (list_length, list_count, list_is_empty, list_get, list_head, list_tail,
// tail, list_reverse, list_prepend, list_append, list_concat, map, filter, fold).

pub record IndexedInt {
    index: Int32,
    value: Int32
}

pub fun list_any: <T>(items: List<T>, pred: T -> Boolean) -> Boolean = {
    val len = items.length
    mut val i = 0
    mut val found = false
    (i < len) && (found |> not) while {
        (items[i] |> pred) then {
            found = true
        } else {
            i = i + 1
        }
    }
    found
}

pub fun list_all: <T>(items: List<T>, pred: T -> Boolean) -> Boolean = {
    val len = items.length
    mut val i = 0
    mut val ok = true
    (i < len) && ok while {
        (items[i] |> pred) then {
            i = i + 1
        } else {
            ok = false
        }
    }
    ok
}

pub fun list_find: <T>(items: List<T>, pred: T -> Boolean) -> Option<T> = {
    val len = items.length
    mut val i = 0
    mut val found = false
    mut val hit: Option<T> = Option::None
    (i < len) && (found |> not) while {
        items[i] { |item|
            (item |> pred) then {
                hit = item Option::Some
                found = true
            } else {
                i = i + 1
            }
        }
    }
    hit
}

pub fun list_take: <T>(items: List<T>, count: Int32) -> List<T> = {
    val limit = count < 0 then {
        0
    } else {
        (count, items.length) min
    }
    [0..limit] map { items[it] }
}

pub fun list_drop: <T>(items: List<T>, count: Int32) -> List<T> = {
    val len = items.length
    val start = count < 0 then {
        0
    } else {
        (count, len) min
    }
    [start..len] map { items[it] }
}

pub fun list_range: (start: Int32, end: Int32) -> List<Int32> = {
    mut val acc: List<Int32> = []
    mut val i = start
    i < end while {
        acc = (acc, i) list_append
        i = i + 1
    }
    acc
}

pub fun list_sum: (items: List<Int32>) -> Int32 = {
    (items, 0, | acc, x | acc + x) fold
}

pub fun list_sum_i64: (items: List<Int64>) -> Int64 = {
    val zero: Int64 = 0
    (items, zero, | acc, x | acc + x) fold
}

pub fun list_sum_f: (items: List<Float64>) -> Float64 = {
    (items, 0.0, | acc, x | acc + x) fold
}

pub fun list_product: (items: List<Int32>) -> Int32 = {
    (items, 1, | acc, x | acc * x) fold
}

pub fun list_enumerate_from: (items: List<Int32>, start: Int32) -> List<IndexedInt> = {
    [0..items.length] map {
        IndexedInt {
            index: start + it,
            value: items[it]
        }
    }
}

pub fun list_zip_with: <A, B, C>(left: List<A>, right: List<B>, combine: (A, B) -> C) -> List<C> = {
    val limit = (left.length, right.length) min
    [0..limit] map { (left[it], right[it]) combine }
}
