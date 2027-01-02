package added

import "ex.com/x/core"

func Pack() { // >Total
	core.Total(nil)    // =Total
	core.New(1).Cost() // =New =Cost
}
