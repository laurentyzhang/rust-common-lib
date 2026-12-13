// SPDX-License-Identifier: GPL-3.0
pragma solidity >=0.8.10;

import "./Helpers.sol";
import "contracts/runtime/Runtime.sol";

// Runtime.uuid() gives a new ID to every call, transaction and job, even jobs making the same call.
contract UuidTest is Parallel {
    Set ids = new Set();
    bytes32 last;

    function testCallsGetDifferentIds() public {
        last = Runtime.uuid();
        require(last != Runtime.uuid());
    }

    // Each identical job adds its own ID, so the three inserts don't collapse into one.
    function testJobsGetDifferentIds() public {
        bytes memory add = abi.encodeWithSignature("add()");
        require(allSucceeded(parallel(add, add, add)));
        require(ids.length() == 3);
    }

    function testTransactionsGetDifferentIds() public {
        require(last != bytes32(0));
        require(Runtime.uuid() != last);
    }

    // Adds a new ID to the set.
    function add() public {
        require(ids.push(uint256(Runtime.uuid())));
    }
}
