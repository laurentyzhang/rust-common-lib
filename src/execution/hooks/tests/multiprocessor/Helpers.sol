// SPDX-License-Identifier: GPL-3.0
pragma solidity >=0.8.10;

// Helpers for the multiprocessor tests ported from the Go repo's
// concurrent/test/unit/multiprocessor. The Rust engine replaced the Go container API at 0x84
// with the Set hook, so the Go concurrent arrays and maps are rebuilt here on the Set and U256
// hooks, and job batches go through `Multiprocessor.run(Job[])` instead of handles.

import "contracts/multiprocessor/Multiprocessor.sol";

/// The Set hook at address(0x84): sets of unique uint256 elements, owned by the calling contract.
interface ISet {
    function insert(bytes32 set, uint256 element) external returns (bool);
    function remove(bytes32 set, uint256 element) external returns (bool);
    function contains(bytes32 set, uint256 element) external view returns (bool);
    function length(bytes32 set) external view returns (uint256);
    function at(bytes32 set, uint256 index) external view returns (bool, uint256);
}

/// The U256 hook at address(0x85): bounded cumulative scalars, owned by the calling contract.
interface IU256 {
    function init(bytes32 key, uint256 min, uint256 max) external returns (bytes32);
    function add(bytes32 key, uint256 delta) external returns (bool);
    function get(bytes32 key) external view returns (uint256);
}

/// Runs calls to the inheriting contract itself as one batch of parallel jobs.
abstract contract Parallel {
    /// Runs one call as a job.
    function parallel(bytes memory a) internal returns (JobResult[] memory) {
        bytes[] memory calls = new bytes[](1);
        calls[0] = a;
        return parallel(calls);
    }

    /// Runs two calls as parallel jobs.
    function parallel(bytes memory a, bytes memory b) internal returns (JobResult[] memory) {
        bytes[] memory calls = new bytes[](2);
        (calls[0], calls[1]) = (a, b);
        return parallel(calls);
    }

    /// Runs three calls as parallel jobs.
    function parallel(bytes memory a, bytes memory b, bytes memory c)
        internal
        returns (JobResult[] memory)
    {
        bytes[] memory calls = new bytes[](3);
        (calls[0], calls[1], calls[2]) = (a, b, c);
        return parallel(calls);
    }

    /// Runs four calls as parallel jobs.
    function parallel(bytes memory a, bytes memory b, bytes memory c, bytes memory d)
        internal
        returns (JobResult[] memory)
    {
        bytes[] memory calls = new bytes[](4);
        (calls[0], calls[1], calls[2], calls[3]) = (a, b, c, d);
        return parallel(calls);
    }

    /// Runs `calls` on this contract as parallel jobs; returns one result per call.
    function parallel(bytes[] memory calls) internal returns (JobResult[] memory) {
        Job[] memory jobs = new Job[](calls.length);
        for (uint256 i = 0; i < calls.length; i++) {
            jobs[i] = Job(address(this), calls[i]);
        }
        return Multiprocessor.run(jobs);
    }

    /// Whether every job succeeded.
    function allSucceeded(JobResult[] memory results) internal pure returns (bool) {
        for (uint256 i = 0; i < results.length; i++) {
            if (!results[i].success) {
                return false;
            }
        }
        return true;
    }
}

/// A concurrent set of unique uint256 elements in the Set hook, in place of the Go concurrent
/// arrays: `push` adds an element, `length` counts the live ones, `get` reads by position.
contract Set {
    ISet private constant API = ISet(address(0x84));
    bytes32 private constant KEY = bytes32(uint256(1));

    /// Adds `element`; false if it is already in the set.
    function push(uint256 element) public returns (bool) {
        return API.insert(KEY, element);
    }

    /// Removes `element`; false if it is not in the set.
    function remove(uint256 element) public returns (bool) {
        return API.remove(KEY, element);
    }

    /// Removes and returns the last element.
    function pop() public returns (uint256 element) {
        bool found;
        (found, element) = API.at(KEY, API.length(KEY) - 1);
        require(found && API.remove(KEY, element));
    }

    /// Whether `element` is in the set.
    function contains(uint256 element) public view returns (bool) {
        return API.contains(KEY, element);
    }

    /// The number of elements.
    function length() public view returns (uint256) {
        return API.length(KEY);
    }

    /// The element at `index` in insertion order, and whether there is one.
    function get(uint256 index) public view returns (uint256 element, bool found) {
        (found, element) = API.at(KEY, index);
    }
}

/// uint256 values keyed by string, in place of the Go StringUint256Map: the live keys in a Set,
/// the values in a mapping.
contract StringUint256Map {
    Set private keys = new Set();
    mapping(bytes32 => uint256) private values;

    /// Sets `key` to `value`, adding the key if it is missing.
    function set(string memory key, uint256 value) public {
        bytes32 hash = keccak256(bytes(key));
        keys.push(uint256(hash));
        values[hash] = value;
    }

    /// Deletes `key`.
    function del(string memory key) public {
        keys.remove(uint256(keccak256(bytes(key))));
    }

    /// The value of `key`, and whether the key is live.
    function get(string memory key) public view returns (uint256 value, bool found) {
        bytes32 hash = keccak256(bytes(key));
        return (values[hash], keys.contains(uint256(hash)));
    }

    /// The number of live keys.
    function nonNilCount() public view returns (uint256) {
        return keys.length();
    }
}

/// Bounded cumulative uint256 values keyed by address, in place of the Go AddressU256CumMap: one
/// U256 hook scalar per key, plus the Set of keys.
contract AddressU256CumMap {
    IU256 private constant API = IU256(address(0x85));
    Set private keys = new Set();

    /// Creates `key` bounded by `min` and `max`, then adds `value`.
    function set(address key, uint256 value, uint256 min, uint256 max) public {
        bytes32 scalar = bytes32(uint256(uint160(key)));
        require(API.init(scalar, min, max) == scalar);
        require(API.add(scalar, value));
        keys.push(uint160(key));
    }

    /// Adds `delta` to `key`.
    function set(address key, uint256 delta) public {
        require(API.add(bytes32(uint256(uint160(key))), delta));
    }

    /// The value of `key`, and whether the key exists.
    function get(address key) public view returns (uint256 value, bool found) {
        return (API.get(bytes32(uint256(uint160(key)))), keys.contains(uint160(key)));
    }

    /// The number of keys.
    function nonNilCount() public view returns (uint256) {
        return keys.length();
    }
}
