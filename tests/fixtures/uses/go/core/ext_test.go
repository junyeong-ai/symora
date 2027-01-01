package core_test

import (
	"testing"

	"ex.com/x/core"
)

func TestExt(t *testing.T) { // >Total
	core.Total(nil) // =Total
	_ = core.New(1).Save() // =New =Item.Save =Save
}
