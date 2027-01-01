//go:build release

package main

import "ex.com/x/core"

func tagged() {
	core.Total(nil) // ~Total
}
