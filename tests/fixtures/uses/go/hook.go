package main

type gate struct {
	hook func(int) int // !hook
}

func opened(g gate) int { // >hook
	return g.hook(1) // =hook
}

func wired() gate {
	return gate{hook: func(a int) int { return a }} // =hook
}
