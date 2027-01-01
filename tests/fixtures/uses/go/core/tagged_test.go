//go:build integration

package core

import "testing"

func TestTagged(t *testing.T) {
	if Total(nil) != 0 { // ~Total
		t.Fail()
	}
}
