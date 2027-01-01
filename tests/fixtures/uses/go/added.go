package main

import again "ex.com/x/core"

func added() { // >Total
	again.Total(nil)    // =Total
	again.New(2).Cost() // =New =Cost
}
