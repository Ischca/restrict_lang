// Ordinary scopes reclaim temporaries and preserve their useful results,
// including when `continue`, `break`, or `return` leaves them early.
fun make_message: (number: Int32) -> String = {
    val temporary = [number, number + 1, number + 2]
    temporary |> list_count
    "scope" + " result"
}

fun first_long: (limit: Int32) -> String = {
    mut val i = 0
    (i < 100000) while {
        i = i + 1
        val scratch = [i, i, i, i]
        (i < 3) then { continue }
        (i > limit) then { return "found" + "!" }
    }
    "none"
}

fun main: () -> Boolean = {
    mut val i = 0
    mut val last = "initial"
    (i < 1000) while {
        last = i |> make_message
        i = i + 1
    }
    mut val found = "initial"
    mut val k = 0
    (k < 200) while {
        found = 10 |> first_long
        k = k + 1
    }
    (last == "scope result") && (found == "found!")
}
