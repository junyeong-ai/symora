//go:build !windows

package main

type pipe struct{ fd int } // !fd

func (p pipe) shut() int { return 1 } // !shut

func slot() pipe { return pipe{} } // !slot

type posixFlusher struct{} // <flusher

func (posixFlusher) flush() int { return 1 } // +flush <flush

var _ flusher = posixFlusher{} // =flusher
