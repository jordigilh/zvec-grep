package com.example.adapter;

public class Child extends Base implements Api {
    private final Base helper = new Base();

    public String describe() {
        return helper.label();
    }

    @Override
    public void serve() {
    }
}
