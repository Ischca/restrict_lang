// Standard Library: Map
//
// Pure-Restrict associative containers `StringMap<V>` and `IntMap<V>`
// implemented with parallel key/value lists for deterministic, GC-free,
// affine-safe execution.

pub record StringMap<V> {
    keys: List<String>,
    values: List<V>
}

pub record IntMap<V> {
    keys: List<Int32>,
    values: List<V>
}

pub fun smap_empty: <V>() -> StringMap<V> = {
    StringMap { keys: [], values: [] }
}

pub fun smap_len: <V>(m: StringMap<V>) -> Int32 = {
    m match {
        StringMap { keys, values } => { keys |> list_length }
    }
}

pub fun smap_keys: <V>(m: StringMap<V>) -> List<String> = {
    m match {
        StringMap { keys, values } => { keys }
    }
}

pub fun smap_values: <V>(m: StringMap<V>) -> List<V> = {
    m match {
        StringMap { keys, values } => { values }
    }
}

pub fun smap_contains: <V>(m: StringMap<V>, key: String) -> Boolean = {
    m match {
        StringMap { keys, values } => {
            val len = keys |> list_length
            key { |target|
                mut val i = 0
                mut val found = false
                (i < len) && (found |> not) while {
                    (keys[i] == target) then {
                        found = true
                    } else {
                        i = i + 1
                    }
                }
                found
            }
        }
    }
}

pub fun smap_get: <V>(m: StringMap<V>, key: String) -> Option<V> = {
    m match {
        StringMap { keys, values } => {
            val len = keys |> list_length
            val found_idx = key { |target|
                mut val i = 0
                mut val found_idx = -1
                (i < len) && (found_idx < 0) while {
                    (keys[i] == target) then {
                        found_idx = i
                    } else {
                        i = i + 1
                    }
                }
                found_idx
            }
            found_idx >= 0 then {
                values[found_idx] Option::Some
            } else {
                Option::None
            }
        }
    }
}

pub fun smap_put: <V>(m: StringMap<V>, key: String, value: V) -> StringMap<V> = {
    m match {
        StringMap { keys, values } => {
            key { |target|
                val len = keys |> list_length
                mut val i = 0
                mut val found_idx = -1
                (i < len) && (found_idx < 0) while {
                    (keys[i] == target) then {
                        found_idx = i
                    } else {
                        i = i + 1
                    }
                }
                found_idx < 0 then {
                    StringMap {
                        keys: (keys, target) list_append,
                        values: (values, value) list_append
                    }
                } else {
                    found_idx == 0 then {
                        mut val new_vs = [value]
                        mut val j = 1
                        j < len while {
                            new_vs = (new_vs, values[j]) list_append
                            j = j + 1
                        }
                        StringMap { keys: keys, values: new_vs }
                    } else {
                        mut val new_vs = [values[0]]
                        mut val j = 1
                        j < found_idx while {
                            new_vs = (new_vs, values[j]) list_append
                            j = j + 1
                        }
                        new_vs = (new_vs, value) list_append
                        mut val k = found_idx + 1
                        k < len while {
                            new_vs = (new_vs, values[k]) list_append
                            k = k + 1
                        }
                        StringMap { keys: keys, values: new_vs }
                    }
                }
            }
        }
    }
}

pub fun smap_remove: <V>(m: StringMap<V>, key: String) -> StringMap<V> = {
    m match {
        StringMap { keys, values } => {
            val len = keys |> list_length
            val found_idx = key { |target|
                mut val i = 0
                mut val found_idx = -1
                (i < len) && (found_idx < 0) while {
                    (keys[i] == target) then {
                        found_idx = i
                    } else {
                        i = i + 1
                    }
                }
                found_idx
            }
            found_idx < 0 then {
                StringMap { keys: keys, values: values }
            } else {
                len <= 1 then {
                    StringMap { keys: [], values: [] }
                } else {
                    val first_i = found_idx == 0 then { 1 } else { 0 }
                    mut val new_ks = [keys[first_i]]
                    mut val new_vs = [values[first_i]]
                    mut val j = first_i + 1
                    j < len while {
                        j != found_idx then {
                            new_ks = (new_ks, keys[j]) list_append
                            new_vs = (new_vs, values[j]) list_append
                        }
                        j = j + 1
                    }
                    StringMap { keys: new_ks, values: new_vs }
                }
            }
        }
    }
}

pub fun imap_empty: <V>() -> IntMap<V> = {
    IntMap { keys: [], values: [] }
}

pub fun imap_len: <V>(m: IntMap<V>) -> Int32 = {
    m match {
        IntMap { keys, values } => { keys |> list_length }
    }
}

pub fun imap_keys: <V>(m: IntMap<V>) -> List<Int32> = {
    m match {
        IntMap { keys, values } => { keys }
    }
}

pub fun imap_values: <V>(m: IntMap<V>) -> List<V> = {
    m match {
        IntMap { keys, values } => { values }
    }
}

pub fun imap_contains: <V>(m: IntMap<V>, key: Int32) -> Boolean = {
    m match {
        IntMap { keys, values } => {
            val len = keys |> list_length
            mut val i = 0
            mut val found = false
            (i < len) && (found |> not) while {
                (keys[i] == key) then {
                    found = true
                } else {
                    i = i + 1
                }
            }
            found
        }
    }
}

pub fun imap_get: <V>(m: IntMap<V>, key: Int32) -> Option<V> = {
    m match {
        IntMap { keys, values } => {
            val len = keys |> list_length
            mut val i = 0
            mut val found_idx = -1
            (i < len) && (found_idx < 0) while {
                (keys[i] == key) then {
                    found_idx = i
                } else {
                    i = i + 1
                }
            }
            found_idx >= 0 then {
                values[found_idx] Option::Some
            } else {
                Option::None
            }
        }
    }
}

pub fun imap_put: <V>(m: IntMap<V>, key: Int32, value: V) -> IntMap<V> = {
    m match {
        IntMap { keys, values } => {
            val len = keys |> list_length
            mut val i = 0
            mut val found_idx = -1
            (i < len) && (found_idx < 0) while {
                (keys[i] == key) then {
                    found_idx = i
                } else {
                    i = i + 1
                }
            }
            found_idx < 0 then {
                IntMap {
                    keys: (keys, key) list_append,
                    values: (values, value) list_append
                }
            } else {
                found_idx == 0 then {
                    mut val new_vs = [value]
                    mut val j = 1
                    j < len while {
                        new_vs = (new_vs, values[j]) list_append
                        j = j + 1
                    }
                    IntMap { keys: keys, values: new_vs }
                } else {
                    mut val new_vs = [values[0]]
                    mut val j = 1
                    j < found_idx while {
                        new_vs = (new_vs, values[j]) list_append
                        j = j + 1
                    }
                    new_vs = (new_vs, value) list_append
                    mut val k = found_idx + 1
                    k < len while {
                        new_vs = (new_vs, values[k]) list_append
                        k = k + 1
                    }
                    IntMap { keys: keys, values: new_vs }
                }
            }
        }
    }
}

pub fun imap_remove: <V>(m: IntMap<V>, key: Int32) -> IntMap<V> = {
    m match {
        IntMap { keys, values } => {
            val len = keys |> list_length
            mut val i = 0
            mut val found_idx = -1
            (i < len) && (found_idx < 0) while {
                (keys[i] == key) then {
                    found_idx = i
                } else {
                    i = i + 1
                }
            }
            found_idx < 0 then {
                IntMap { keys: keys, values: values }
            } else {
                len <= 1 then {
                    IntMap { keys: [], values: [] }
                } else {
                    val first_i = found_idx == 0 then { 1 } else { 0 }
                    mut val new_ks = [keys[first_i]]
                    mut val new_vs = [values[first_i]]
                    mut val j = first_i + 1
                    j < len while {
                        j != found_idx then {
                            new_ks = (new_ks, keys[j]) list_append
                            new_vs = (new_vs, values[j]) list_append
                        }
                        j = j + 1
                    }
                    IntMap { keys: new_ks, values: new_vs }
                }
            }
        }
    }
}
