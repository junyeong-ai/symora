package main

type pipe struct{ fd int } // !fd

func (p *pipe) shut() int { return 2 } // !shut

func slot() *pipe { return &pipe{} } // !slot
