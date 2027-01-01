package main

func drain() int { // >slot >shut
	p := slot()            // =slot
	return p.shut() + p.fd // =shut =fd
}

type flusher interface { // !flusher
	flush() int // !flush
}
