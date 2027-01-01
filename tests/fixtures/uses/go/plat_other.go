//go:build !windows

package main

import "ex.com/x/core"

func platform() { // >Total
	core.Total([]int{1}) // =Total
}
