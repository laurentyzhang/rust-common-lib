// SPDX-License-Identifier: GPL-3.0
pragma solidity >=0.8.10;

// Ported from the Go repo's concurrent/test/unit/multiprocessor/multiprocessor.collision.t.sol.
// The Rust engine's conflict detector skips write-only accesses, so the jobs meant to collide
// read and write the shared slot (`+=`) instead of only assigning it.

import "./Helpers.sol";

contract SimpleConflictTest is Parallel {
    uint256 data;

    function testCall() public {
        parallel(
            abi.encodeWithSignature("assign(uint256)", 1),
            abi.encodeWithSignature("assign(uint256)", 2)
        );

        require(data == 1 || data == 2);
    }

    function assign(uint256 v) public {
        data = v;
    }
}

contract ParaFixedLengthWithConflictRollbackTest is Parallel {
    Set container = new Set();
    uint256[2] results;

    function testCall() public {
        parallel(
            abi.encodeWithSignature("worker(uint256)", 1),
            abi.encodeWithSignature("worker(uint256)", 2)
        );
        require(container.length() == 1);

        appender(3);
        require(container.length() == 2);
    }

    function worker(uint256 id) public {
        parallel(abi.encodeWithSignature("appender(uint256)", id));

        // Both workers update the results, so only one lands, with its own job's push.
        results[0] += 1;
        results[1] += 1;
    }

    function appender(uint256 element) public {
        container.push(element);
    }
}

contract ParentChildBranchConflictTest is Parallel {
    Set container = new Set();
    uint256[2] results0;

    function testCall() public {
        parallel(abi.encodeWithSignature("worker0()"), abi.encodeWithSignature("worker1()"));
        // worker1's job updates results0 too, so one worker is rolled back: worker0, or worker1
        // with its job.
        uint256 pushed = container.length();
        require((pushed == 1 && results0[0] == 2) || (pushed == 2 && results0[0] == 1));
    }

    function worker0() public {
        results0[0] += 2;
        Multiprocessor.run(new Job[](0));

        container.push(1);
    }

    function worker1() public {
        parallel(abi.encodeWithSignature("appender10()"));

        container.push(2);
    }

    function appender10() public {
        container.push(3);
        results0[0] += 1;
    }
}

contract ParaSubbranchConflictTest is Parallel {
    Set container = new Set();
    uint256[2] results0;
    uint256[2] results1;

    function testCall() public {
        parallel(
            abi.encodeWithSignature("worker0(uint256)", 1),
            abi.encodeWithSignature("worker1(uint256)", 2)
        );
        // Each worker's two jobs collide and one is rolled back: (1 + 1) + (1 + 1).
        require(container.length() == 4);
    }

    function worker0(uint256 id) public {
        parallel(
            abi.encodeWithSignature("appender00(uint256)", 10),
            abi.encodeWithSignature("appender01(uint256)", 11)
        );

        container.push(id);
    }

    function appender00(uint256 element) public {
        container.push(element);
        results0[0] += 1;
    }

    function appender01(uint256 element) public {
        container.push(element);
        results0[0] += 1;
    }

    // Its jobs collide on results1[0]: one updates it, the other reads it.
    function worker1(uint256 id) public {
        parallel(
            abi.encodeWithSignature("appender10(uint256)", 20),
            abi.encodeWithSignature("appender11(uint256)", 21)
        );

        container.push(id);
    }

    function appender10(uint256 element) public {
        container.push(element);
        results1[0] += 1;
    }

    function appender11(uint256 element) public {
        container.push(element);
        require(results1[0] < 2);
    }
}
