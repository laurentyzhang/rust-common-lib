// SPDX-License-Identifier: GPL-3.0
pragma solidity >=0.8.10;

// Ported from the Go repo's concurrent/test/unit/multiprocessor/multiprocessor.recursive.t.sol.
// Jobs are numbered as a binary heap (the jobs of job `id` are 2 * id + 1 and 2 * id + 2), so
// every job pushes a distinct element.
//
// Nesting: the Rust engine runs jobs up to four levels deep; a fourth-level job's own `run` is
// declined, which reverts that job. So unbounded recursion keeps three levels of effects, where
// the Go engine kept four.

import "./Helpers.sol";

contract MaxRecursiveDepth4Test is Parallel {
    Set container = new Set();

    function testCall() public {
        parallel(
            abi.encodeWithSignature("add(uint256)", 1),
            abi.encodeWithSignature("add(uint256)", 2)
        );

        require(container.length() == 14); // 2 + 4 + 8
    }

    function add(uint256 id) public {
        parallel(
            abi.encodeWithSignature("add2(uint256)", 2 * id + 1),
            abi.encodeWithSignature("add2(uint256)", 2 * id + 2)
        );
        container.push(id);
    }

    function add2(uint256 id) public {
        parallel(
            abi.encodeWithSignature("add3(uint256)", 2 * id + 1),
            abi.encodeWithSignature("add3(uint256)", 2 * id + 2)
        );
        container.push(id);
    }

    function add3(uint256 id) public {
        container.push(id);
    }
}

contract MaxSelfRecursiveDepth4Test is Parallel {
    Set container = new Set();

    function testCall() public {
        parallel(
            abi.encodeWithSignature("add(uint256)", 1),
            abi.encodeWithSignature("add(uint256)", 2)
        );
        require(container.length() == 14); // 2 + 4 + 8
    }

    function add(uint256 id) public {
        parallel(
            abi.encodeWithSignature("add(uint256)", 2 * id + 1),
            abi.encodeWithSignature("add(uint256)", 2 * id + 2)
        );
        container.push(id);
    }
}

contract MaxRecursiveDepthOffLimitTest is Parallel {
    Set container = new Set();
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        U256.init(CUMULATIVE, 0, 200);
    }

    function testCall() public {
        U256.add(CUMULATIVE, 2);

        container.push(0);
        parallel(
            abi.encodeWithSignature("add(uint256)", 1),
            abi.encodeWithSignature("add(uint256)", 2)
        );

        require(container.length() == 15); // 1 + (2 + 4 + 8)
        require(U256.get(CUMULATIVE) == 30); // 2 + 2 * 14
    }

    function add(uint256 id) public {
        U256.add(CUMULATIVE, 2);
        parallel(
            abi.encodeWithSignature("add(uint256)", 2 * id + 1),
            abi.encodeWithSignature("add(uint256)", 2 * id + 2)
        );
        container.push(id);
    }
}

contract MixedRecursiveMultiprocessorTest is Parallel {
    Set container = new Set();
    uint256[2] results;
    bytes32 constant CUMULATIVE = "cumulative";
    bytes32 constant CUMULATIVE2 = "cumulative2";

    constructor() {
        U256.init(CUMULATIVE, 0, 100);
        U256.init(CUMULATIVE2, 50, 80);
    }

    function testCall() public {
        U256.add(CUMULATIVE, 50);
        container.push(0);
        // Each odd job's even job adds 70 to CUMULATIVE2, at most 80: only one odd job lands.
        parallel(
            abi.encodeWithSignature("odd(uint256)", 1),
            abi.encodeWithSignature("odd(uint256)", 2)
        );
        require(container.length() == 3);

        require(results[0] == 11);
        require(results[1] == 12);
        require(U256.get(CUMULATIVE) == 55);
        require(U256.get(CUMULATIVE2) == 70);
    }

    function odd(uint256 id) public {
        U256.add(CUMULATIVE, 10);
        parallel(abi.encodeWithSignature("even(uint256)", 10 + id));
        container.push(id);
    }

    function even(uint256 id) public {
        U256.sub(CUMULATIVE, 5);
        U256.add(CUMULATIVE2, 70);
        results[0] = 11;
        results[1] = 12;
        container.push(id);
    }
}
