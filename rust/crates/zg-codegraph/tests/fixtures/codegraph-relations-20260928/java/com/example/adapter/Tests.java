package com.example.adapter;

import com.example.adapter.runtime.Invoker;
import org.junit.jupiter.api.Test;

public class Tests {
    @Test
    public void checkChild() {
        Child child = new Child();
        child.describe();
    }

    @Test
    public void checkInvoker() {
        Invoker invoker = new Invoker();
        invoker.invoke("request");
    }
}
