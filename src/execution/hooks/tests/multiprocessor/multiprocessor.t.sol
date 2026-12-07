// SPDX-License-Identifier: GPL-3.0
pragma solidity >=0.8.10;

// Ported from the Go repo's concurrent/test/unit/multiprocessor/multiprocessor.t.sol to the Rust
// engine's APIs (see Helpers.sol). Set elements are unique, so pushes that the Go arrays took as
// duplicates push distinct elements here.

import "./Helpers.sol";

// Jobs create distinct U256 scalars in parallel.
contract U256CumulativeParallelInitTest is Parallel {
    function testCall() public {
        require(allSucceeded(parallel(
            abi.encodeWithSignature("init(uint256)", 0),
            abi.encodeWithSignature("init(uint256)", 1)
        )));

        require(U256.get(bytes32(uint256(0))) == 11);
        require(U256.get(bytes32(uint256(1))) == 12);
    }

    function init(uint256 idx) public returns (uint256) {
        U256.init(bytes32(idx), 1, 100);
        U256.add(bytes32(idx), idx + 11);
        return idx + 11;
    }
}

// More parallel jobs than the Go test's processors.
contract U256ParallelInitTestExeceed is Parallel {
    Set[] containers = new Set[](3);

    function testCall() public {
        parallel(
            abi.encodeWithSignature("init(uint256)", 0),
            abi.encodeWithSignature("init(uint256)", 1),
            abi.encodeWithSignature("init(uint256)", 2)
        );

        require(containers[0].length() == 1);
        require(containers[1].length() == 1);
        require(containers[2].length() == 1);
    }

    function init(uint256 idx) public {
        bytes32 salt = keccak256(abi.encode(idx));
        containers[idx] = new Set{salt: salt}();
        containers[idx].push(idx);
    }
}

contract U256ParallelPopTest is Parallel {
    Set container = new Set();

    function testCall() public {
        container.push(1);
        container.push(2);
        require(container.length() == 2);

        parallel(abi.encodeWithSignature("popLive()"), abi.encodeWithSignature("popLive()"));

        // Both pops read the length, so they collide and one is rolled back.
        require(container.length() == 1);
    }

    function popLive() public {
        container.popLive();
    }
}

contract U256ParallelConflictTest is Parallel {
    Set container = new Set();

    function setUp() public {
        container.push(10);
        container.push(20);
        container.push(30);
        require(container.length() == 3);
    }

    function testCall() public {
        setUp();

        require(allSucceeded(parallel(abi.encodeWithSignature("get(uint256)", 0))));
    }

    function get(uint256 idx) public view returns (uint256, bool) {
        return container.get(idx);
    }
}

contract U256ParallelTest is Parallel {
    Set container = new Set();

    function assertGet(uint256 idx, uint256 expected) internal view {
        (uint256 value, bool ok) = container.get(idx);
        require(ok && value == expected);
    }

    function testCall() public {
        require(container.length() == 0);

        container.push(10);
        container.push(20);
        container.push(30);
        require(container.length() == 3);

        parallel(
            abi.encodeWithSignature("push(uint256)", 41),
            abi.encodeWithSignature("push(uint256)", 51)
        );

        require(container.length() == 5);

        assertGet(0, 10);
        assertGet(1, 20);
        assertGet(2, 30);
        assertGet(3, 41);
        assertGet(4, 51);

        require(container.popLive() == 51);
        require(container.length() == 4);

        parallel(
            abi.encodeWithSignature("get(uint256)", 0),
            abi.encodeWithSignature("get(uint256)", 1)
        );

        popLive();
        require(container.length() == 3);

        popLive();
        require(container.length() == 2);

        // One conflict, so only one pop takes effect.
        parallel(abi.encodeWithSignature("popLive()"), abi.encodeWithSignature("popLive()"));

        require(container.length() == 1);
    }

    function push(uint256 v) public {
        container.push(v);
    }

    function get(uint256 idx) public view returns (uint256, bool) {
        return container.get(idx);
    }

    function popLive() public {
        container.popLive();
    }
}

contract ArrayOfU256ParallelTest is Parallel {
    Set[] array;

    function assertGet(uint256 id, uint256 idx, uint256 expected) internal view {
        (uint256 value, bool ok) = array[id].get(idx);
        require(ok && value == expected);
    }

    function setUp() public {
        array.push(new Set());
        array.push(new Set());
    }

    function testCall() public {
        setUp();
        push(0, 11);
        push(0, 12);

        parallel(
            abi.encodeWithSignature("push(uint256,uint256)", 0, 13),
            abi.encodeWithSignature("push(uint256,uint256)", 0, 14),
            abi.encodeWithSignature("push(uint256,uint256)", 1, 51),
            abi.encodeWithSignature("push(uint256,uint256)", 1, 52)
        );

        require(array[0].length() == 4);
        require(array[1].length() == 2);

        assertGet(0, 0, 11);
        assertGet(0, 1, 12);
        assertGet(0, 2, 13);
        assertGet(0, 3, 14);

        assertGet(1, 0, 51);
        assertGet(1, 1, 52);
    }

    function push(uint256 id, uint256 v) public {
        array[id].push(v);
    }
}

contract ParaAssingmentTest is Parallel {
    uint256 _1;
    uint256 _2;

    function testCall() public {
        parallel(
            abi.encodeWithSignature("assigner(uint256)", 0),
            abi.encodeWithSignature("assigner(uint256)", 1)
        );

        assert(_1 == 10);
        assert(_2 == 11);
    }

    function assigner(uint256 v) public {
        if (v == 0) {
            _1 = v + 10;
            return;
        }
        _2 = v + 10;
    }
}

contract ParaNativeArrayAssignmentTest is Parallel {
    uint256[2] results;

    function testCall() public {
        parallel(
            abi.encodeWithSignature("assigner(uint256)", 0),
            abi.encodeWithSignature("assigner(uint256)", 1)
        );

        assert(results[0] == 10);
        assert(results[1] == 11);
    }

    function assigner(uint256 v) public {
        results[v] = v + 10;
    }
}

contract ParaFixedLengthWithConflictTest is Parallel {
    Set container = new Set();
    uint256[2] results;

    function testCall() public {
        results[0] = 100;
        results[1] = 200;
        parallel(
            abi.encodeWithSignature("updater(uint256)", 11),
            abi.encodeWithSignature("updater(uint256)", 33),
            abi.encodeWithSignature("updater(uint256)", 55)
        );
        require(results[0] == 111); // 33 and 55 are rolled back due to conflicts
        require(results[1] == 211);
        require(container.length() == 1);
    }

    function updater(uint256 num) public {
        results[0] += num;
        results[1] += num;
        container.push(num);
    }
}

contract ParaContainerConcurrentPushTest is Parallel {
    Set container = new Set();
    Set container2 = new Set();

    function testCall() public {
        container.push(1);

        parallel(
            abi.encodeWithSignature("appender(uint256)", 2),
            abi.encodeWithSignature("appender(uint256)", 3)
        );
        require(container.length() == 3);
        require(container2.length() == 2);
        container.push(4);
        require(container.length() == 4);
    }

    function appender(uint256 element) public {
        container.push(element);
        container2.push(element);
    }
}

contract MultiTempParaTest is Parallel {
    Set container = new Set();

    function testCall() public {
        parallel(
            abi.encodeWithSignature("appender(uint256)", 1),
            abi.encodeWithSignature("appender(uint256)", 2)
        );
        require(container.length() == 2);

        parallel(
            abi.encodeWithSignature("appender(uint256)", 3),
            abi.encodeWithSignature("appender(uint256)", 4)
        );
        require(container.length() == 4);
    }

    function appender(uint256 element) public {
        container.push(element);
    }
}

contract MultiGlobalParaSingleInUse is Parallel {
    Set container = new Set();

    function testCall() public {
        parallel(abi.encodeWithSignature("appender(uint256)", 1));
        require(container.length() == 2);
    }

    function appender(uint256 element) public {
        container.push(element);
        container.push(element + 1);
    }
}

contract MultiprocessorConcurrentBool is Parallel {
    Set container = new Set();

    function testCall() public {
        parallel(
            abi.encodeWithSignature("appender(uint256)", 1),
            abi.encodeWithSignature("appender(uint256)", 2)
        );
        require(container.length() == 2);

        parallel(
            abi.encodeWithSignature("appender(uint256)", 3),
            abi.encodeWithSignature("appender(uint256)", 4)
        );
        require(container.length() == 4);

        container.push(5);
        require(container.length() == 5);
    }

    function appender(uint256 element) public {
        container.push(element);
    }
}

contract MultiLocalParaTestWithClear is Parallel {
    Set container = new Set();

    function testCall() public {
        parallel(abi.encodeWithSignature("appender(uint256)", 1));
        require(container.length() == 1);

        parallel(abi.encodeWithSignature("appender(uint256)", 2));
        require(container.length() == 2);

        parallel(
            abi.encodeWithSignature("appender(uint256)", 3),
            abi.encodeWithSignature("appender(uint256)", 4)
        );
        require(container.length() == 4);
    }

    function appender(uint256 element) public {
        container.push(element);
    }
}

contract ParallelizerArrayTest is Parallel {
    Set container = new Set();

    function testCall() public {
        parallel(
            abi.encodeWithSignature("appender(uint256)", 1),
            abi.encodeWithSignature("appender(uint256)", 2)
        );
        require(container.length() == 2);

        parallel(
            abi.encodeWithSignature("appender(uint256)", 3),
            abi.encodeWithSignature("appender(uint256)", 4)
        );
        require(container.length() == 4);
    }

    function appender(uint256 element) public {
        container.push(element);
    }
}

contract MultiParaCumulativeU256 is Parallel {
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        U256.init(CUMULATIVE, 0, 100);
    }

    function testCall() public {
        parallel(abi.encodeWithSignature("add(uint256)", 2));
        require(U256.get(CUMULATIVE) == 2);

        parallel(abi.encodeWithSignature("add(uint256)", 3));
        require(U256.get(CUMULATIVE) == 5);

        parallel(abi.encodeWithSignature("sub(uint256)", 4));
        require(U256.get(CUMULATIVE) == 1);

        add(3);
        require(U256.get(CUMULATIVE) == 4);
    }

    function add(uint256 elem) public {
        U256.add(CUMULATIVE, elem);
    }

    function sub(uint256 elem) public {
        U256.sub(CUMULATIVE, elem);
    }
}

contract MultiParaCumulativeU256WithParent is Parallel {
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        U256.init(CUMULATIVE, 0, 100);
    }

    function testCall() public {
        U256.add(CUMULATIVE, 1);

        parallel(abi.encodeWithSignature("add(uint256)", 2));
        require(U256.get(CUMULATIVE) == 3);

        parallel(abi.encodeWithSignature("add(uint256)", 3));
        require(U256.get(CUMULATIVE) == 6);

        parallel(
            abi.encodeWithSignature("sub(uint256)", 2),
            abi.encodeWithSignature("sub(uint256)", 2),
            abi.encodeWithSignature("add(uint256)", 1)
        );
        require(U256.get(CUMULATIVE) == 3);

        add(3);
        require(U256.get(CUMULATIVE) == 6);
    }

    function add(uint256 elem) public {
        U256.add(CUMULATIVE, elem);
    }

    function sub(uint256 elem) public {
        U256.sub(CUMULATIVE, elem);
    }
}

contract MultiCumulativeU256ConcurrentOperation is Parallel {
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        U256.init(CUMULATIVE, 0, 100);
    }

    function testCall() public {
        // Each job sees 0, so the subtraction fails on its own.
        parallel(
            abi.encodeWithSignature("add(uint256)", 2),
            abi.encodeWithSignature("add(uint256)", 2),
            abi.encodeWithSignature("sub(uint256)", 2)
        );
        require(U256.get(CUMULATIVE) == 4);

        add(3);
        require(U256.get(CUMULATIVE) == 7);
    }

    function add(uint256 elem) public {
        U256.add(CUMULATIVE, elem);
    }

    function sub(uint256 elem) public {
        U256.sub(CUMULATIVE, elem);
    }
}

contract RecursiveParallelizerOnNativeArrayTest is Parallel {
    uint256[2] results;

    function testCall() public {
        parallel(abi.encodeWithSignature("add()"));

        require(results[0] == 11);
        require(results[1] == 12);
    }

    function add() public {
        parallel(abi.encodeWithSignature("add2()"));
    }

    function add2() public {
        results[0] = 11;
        results[1] = 12;
    }
}

contract RecursiveAssignerTest is Parallel {
    uint256[4] array;

    function testCall() public {
        parallel(
            abi.encodeWithSignature("proxy(uint256)", 0),
            abi.encodeWithSignature("proxy(uint256)", 1)
        );

        require(array[0] == 10);
        require(array[1] == 21);
        require(array[2] == 12);
        require(array[3] == 23);
    }

    function proxy(uint256 idx) public {
        parallel(
            abi.encodeWithSignature("assign(uint256,uint256,uint256)", idx, 0, 10),
            abi.encodeWithSignature("assign(uint256,uint256,uint256)", idx, 1, 20)
        );
    }

    function assign(uint256 idx, uint256 i, uint256 v) public {
        array[idx * 2 + i] = v + idx * 2 + i;
    }
}

contract RecursiveParallelizerOnContainerTest is Parallel {
    uint256[2] results;
    Set container = new Set();
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        U256.init(CUMULATIVE, 0, 100);
    }

    function testCall() public {
        parallel(abi.encodeWithSignature("add()"));

        require(results[0] == 11);
        require(results[1] == 12);
        require(container.length() == 2);
        require(U256.get(CUMULATIVE) == 5);
    }

    function add() public {
        container.push(1);
        U256.add(CUMULATIVE, 10);
        parallel(abi.encodeWithSignature("add2()"));
    }

    function add2() public {
        container.push(2);
        U256.sub(CUMULATIVE, 5);
        results[0] = 11;
        results[1] = 12;
    }
}

contract SimpleParaCumU256SubTest is Parallel {
    bytes32 constant COUNTER = "counter";

    constructor() {
        U256.init(COUNTER, 0, 100);
    }

    function testCall() public {
        parallel(
            abi.encodeWithSignature("add(uint256)", 40),
            abi.encodeWithSignature("add(uint256)", 40)
        );

        require(U256.get(COUNTER) == 80);

        // From 80, adding 80 or 60 passes the upper bound of 100, so all three additions fail.
        U256.add(COUNTER, 80);
        parallel(
            abi.encodeWithSignature("add(uint256)", 60),
            abi.encodeWithSignature("add(uint256)", 60)
        );
        require(U256.get(COUNTER) == 80);
    }

    function add(uint256 v) public {
        U256.add(COUNTER, v);
    }
}

contract ParaCumU256SubTest is Parallel {
    bytes32 constant COUNTER = "counter";

    constructor() {
        U256.init(COUNTER, 0, 100);
    }

    function setUp() public {
        U256.add(COUNTER, 100);
    }

    function testCall() public {
        setUp();
        parallel(
            abi.encodeWithSignature("sub(uint256)", 40),
            abi.encodeWithSignature("sub(uint256)", 40)
        );

        require(U256.get(COUNTER) == 20);

        // Each subtraction fits alone, not both: one is rolled back.
        U256.add(COUNTER, 80);
        parallel(
            abi.encodeWithSignature("sub(uint256)", 60),
            abi.encodeWithSignature("sub(uint256)", 60)
        );
        require(U256.get(COUNTER) == 40);
    }

    function sub(uint256 v) public {
        U256.sub(COUNTER, v);
    }
}

contract ParallelCumulativeU256 is Parallel {
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        U256.init(CUMULATIVE, 0, 100);
    }

    function setUp() public {
        U256.add(CUMULATIVE, 1);
        U256.sub(CUMULATIVE, 1);
    }

    function testCall() public {
        setUp();
        parallel(
            abi.encodeWithSignature("add(uint256)", 2),
            abi.encodeWithSignature("add(uint256)", 2),
            abi.encodeWithSignature("add(uint256)", 1)
        );
        require(U256.get(CUMULATIVE) == 5);

        parallel(
            abi.encodeWithSignature("add(uint256)", 1),
            abi.encodeWithSignature("add(uint256)", 2),
            abi.encodeWithSignature("sub(uint256)", 2)
        );
        require(U256.get(CUMULATIVE) == 6);

        parallel(abi.encodeWithSignature("sub(uint256)", 1));
        require(U256.get(CUMULATIVE) == 5);

        parallel(abi.encodeWithSignature("add(uint256)", 2));
        require(U256.get(CUMULATIVE) == 7);

        parallel(
            abi.encodeWithSignature("add(uint256)", 1), // 7 + 50 + 1 < 100 => 58
            abi.encodeWithSignature("add(uint256)", 50), // 7 + 50 < 100 => 57
            abi.encodeWithSignature("add(uint256)", 50) // 7 + 50 + 50 > 100, still 57
        );

        require(U256.get(CUMULATIVE) == 58);
    }

    function add(uint256 elem) public {
        U256.add(CUMULATIVE, elem);
    }

    function sub(uint256 elem) public {
        U256.sub(CUMULATIVE, elem);
    }
}

contract ThreadingCumulativeU256SameMpMulti is Parallel {
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        U256.init(CUMULATIVE, 0, 100);
    }

    function testCall() public {
        parallel(abi.encodeWithSignature("add(uint256)", 2));
        parallel(abi.encodeWithSignature("add(uint256)", 2));
        parallel(abi.encodeWithSignature("sub(uint256)", 2));

        add(2);
        require(U256.get(CUMULATIVE) == 4);
    }

    function add(uint256 elem) public {
        U256.add(CUMULATIVE, elem);
    }

    function sub(uint256 elem) public {
        U256.sub(CUMULATIVE, elem);
    }
}

// Parallel additions to a plain variable: both read and write it, so one is rolled back.
contract U256ParaCompute is Parallel {
    uint256 num = 0;

    function testCall() public {
        parallel(
            abi.encodeWithSignature("add(uint256)", 2),
            abi.encodeWithSignature("add(uint256)", 2)
        );
        require(num == 2);
    }

    function add(uint256 elem) public {
        num += elem;
    }
}

// Parallel additions to a U256 scalar: deltas commute, so both land.
contract CumulativeU256ParaCompute is Parallel {
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        U256.init(CUMULATIVE, 0, 100);
    }

    function testCalculate() public {
        parallel(
            abi.encodeWithSignature("add(uint256)", 2),
            abi.encodeWithSignature("add(uint256)", 2)
        );
        require(U256.get(CUMULATIVE) == 4);
    }

    function add(uint256 elem) public {
        U256.add(CUMULATIVE, elem);
    }
}

// Parallel deltas to an I256 scalar commute, so both land, and the value may go negative.
contract CumulativeI256ParaCompute is Parallel {
    bytes32 constant CUMULATIVE = "cumulative";

    constructor() {
        I256.init(CUMULATIVE, -100, 100);
    }

    function testCall() public {
        parallel(
            abi.encodeWithSignature("add(uint256)", 2),
            abi.encodeWithSignature("sub(uint256)", 5)
        );
        require(I256.get(CUMULATIVE) == -3);

        // From -3, subtracting 98 passes the lower bound of -100: rejected, value unchanged.
        require(!I256.sub(CUMULATIVE, 98));
        require(I256.get(CUMULATIVE) == -3);
    }

    function add(uint256 elem) public {
        I256.add(CUMULATIVE, elem);
    }

    function sub(uint256 elem) public {
        I256.sub(CUMULATIVE, elem);
    }
}

contract ParaRwConflictTest is Parallel {
    uint256 counter = 0;
    uint256 counterCopy = 0;

    function testCall() public {
        parallel(
            abi.encodeWithSignature("write(uint256)", 11),
            abi.encodeWithSignature("read()")
        );

        require(counterCopy == 0);
        require(counter == 11);
    }

    function read() public {
        counterCopy = counter;
    }

    function write(uint256 v) public {
        counter = v;
    }
}

// The second job's selector matches no function, so it reverts and changes nothing.
contract ParaPayableConflictTest is Parallel {
    uint256 counter = 0;
    uint256 counterCopy = 0;

    function testCall() public {
        parallel(abi.encodeWithSignature("read()"), abi.encodeWithSignature("write()", 11));

        require(counterCopy == 0);
        require(counter == 0);
    }

    function read() public {
        counterCopy = counter;
    }

    function write(uint256 v) public {
        counter = v;
    }
}

contract ParaDeletions is Parallel {
    StringUint256Map addBoolLookup = new StringUint256Map();

    function assertGet(string memory key, uint256 expected) internal view {
        (uint256 value, bool ok) = addBoolLookup.get(key);
        require(ok && value == expected);
    }

    function assertMissing(string memory key) internal view {
        (, bool ok) = addBoolLookup.get(key);
        require(!ok);
    }

    function setUp() public {
        addBoolLookup.set("key 0", 100);
        addBoolLookup.set("key 1", 200);
        addBoolLookup.set("key 2", 300);
    }

    function testCall() public {
        setUp();
        del("key 0");
        assertMissing("key 0");
        assertGet("key 1", 200);
        assertGet("key 2", 300);

        parallel(
            abi.encodeWithSignature("del(string)", "key 0"),
            abi.encodeWithSignature("del(string)", "key 2")
        );

        require(addBoolLookup.nonNilCount() == 1);

        parallel(
            abi.encodeWithSignature("add(string,uint256)", "key 10", 21),
            abi.encodeWithSignature("add(string,uint256)", "key 23", 31)
        );

        require(addBoolLookup.nonNilCount() == 3);
        assertGet("key 10", 21);
        assertGet("key 23", 31);

        // Set a new value for one key and delete another: no conflict.
        parallel(
            abi.encodeWithSignature("del(string)", "key 10"),
            abi.encodeWithSignature("add(string,uint256)", "key 23", 41)
        );

        require(addBoolLookup.nonNilCount() == 2);

        parallel(
            abi.encodeWithSignature("add(string,uint256)", "key 10", 21), // Added back
            abi.encodeWithSignature("add(string,uint256)", "key 23", 41)
        );
        require(addBoolLookup.nonNilCount() == 3);
        assertGet("key 10", 21);
        assertGet("key 23", 41);
    }

    function add(string memory key, uint256 v) public {
        addBoolLookup.set(key, v);
    }

    function del(string memory key) public {
        addBoolLookup.del(key);
    }
}

contract ParaAddressUint256PushSetConflictTest is Parallel {
    AddressU256CumMap container = new AddressU256CumMap();
    address addr1 = 0x1111111110123456789012345678901234567890;
    address addr2 = 0x2222222220123456789012345678901234567890;

    function assertGet(address key, uint256 expected) internal view {
        (uint256 value, bool ok) = container.get(key);
        require(ok && value == expected);
    }

    function testCall() public {
        container.set(addr1, 18, 17, 111);
        assertGet(addr1, 18);

        parallel(abi.encodeWithSignature("setter()"), abi.encodeWithSignature("pusher()"));

        assertGet(addr1, 19); // Sequentially added
        assertGet(addr2, 33); // Concurrently added
    }

    function setter() public {
        container.set(addr1, 1); // Add 1
    }

    function pusher() public {
        container.set(addr2, 33, 17, 111);
    }
}

contract ParaAddressUint256ConflictTest is Parallel {
    AddressU256CumMap container = new AddressU256CumMap();

    address addr1 = 0x1111111110123456789012345678901234567890;
    address addr2 = 0x2222222220123456789012345678901234567890;
    address addr3 = 0x3333337890123456789012345678901234567890;
    address addr4 = 0x4444444440123456789012345678901234567890;
    address addr5 = 0x5555555550123456789012345678901234567890;

    address[] public addrs;

    function assertGet(address key, uint256 expected) internal view {
        (uint256 value, bool ok) = container.get(key);
        require(ok && value == expected);
    }

    function setUp() public {
        addrs.push(addr1);
        addrs.push(addr2);
        addrs.push(addr3);
        addrs.push(addr4);
        addrs.push(addr5);
    }

    function testCall() public {
        setUp();

        container.set(addr1, 18, 17, 111);
        container.set(addr2, 19, 18, 112);
        container.set(addr3, 20, 19, 113);

        assertGet(addr1, 18);
        assertGet(addr2, 19);
        assertGet(addr3, 20);
        require(container.nonNilCount() == 3);

        parallel(
            abi.encodeWithSignature("setter(uint256)", 1), // Addr 2: 19 + 1
            abi.encodeWithSignature("setter(uint256)", 2), // Addr 3: 20 + 1
            abi.encodeWithSignature("pusher(uint256)", 3), // Addr 4
            abi.encodeWithSignature("pusher(uint256)", 4) // Addr 5
        );

        assertGet(addr1, 18);
        assertGet(addr2, 20);
        assertGet(addr3, 21);
        assertGet(addr4, 33);
        assertGet(addr5, 34);
        require(container.nonNilCount() == 5);
    }

    function setter(uint256 num) public {
        container.set(addrs[num], 1); // Add 1
    }

    function pusher(uint256 num) public {
        container.set(addrs[num], 30 + num, 17, 111);
    }
}
