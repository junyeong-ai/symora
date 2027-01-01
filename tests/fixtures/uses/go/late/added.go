//go:build windows

package late

import "ex.com/x/core"

func Late() { // >Total
	core.Total(nil) // =Total
}
