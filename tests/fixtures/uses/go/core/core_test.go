package core

import "testing"

func TestTotal(t *testing.T) { // >Total
	if Total(nil) != 0 { // =Total
		t.Fail()
	}
	hidden() // =hidden
}
