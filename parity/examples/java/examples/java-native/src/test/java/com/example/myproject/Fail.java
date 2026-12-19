package com.example.myproject;

/** Always fails. */
public class Fail {
  public static void main(String[] args) {
    throw new AssertionError("This is an expected test failure.");
  }
}
